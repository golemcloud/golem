---
name: golem-update-running-agents
description: "Updating running actors (agents) to a new component version. Use when asked to update existing actors, explain automatic or manual update modes, or trigger updates via the CLI or deploy command."
---

# Updating Running Actors

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

When a new version of a component is deployed, existing running actors **continue using their previous version** by default. To move actors to the new version, you must explicitly trigger an update using one of the methods below.

## Update Modes

Golem supports two update modes:

| Mode | CLI Value | Description |
|------|-----------|-------------|
| **Automatic** | `auto` (default) | When the request reaches the queue head, selects a usable automatic snapshot of the source revision, restores the actor's files and the state from it, and replays the history after it; otherwise replays retained history from the authoritative recovery baseline. Fails if the replay diverges. |
| **Manual** | `manual` | Uses user-defined `save-snapshot` and `load-snapshot` functions to serialize the actor's state from the old version and restore it in the new version. Required when the new component is incompatible with the old one (changed function signatures, removed functions, restructured state). |

### When to Use Each Mode

- **Use `auto`** when the target can replay the relevant retained history. For periodically snapshotted actors, Golem starts from a usable snapshot and validates only the history after it; without a usable snapshot it validates the complete retained history from the authoritative baseline.
- **Use `manual`** when the change is breaking — renamed or removed functions, changed parameter types, restructured internal state. The actor's state must be explicitly migrated via snapshot functions.

## Method 1: Update During Deploy

The simplest way to update actors is to pass `--update-actors` (or `-u`) to `golem deploy`:

```shell
golem deploy --yes --update-actors auto
golem deploy --yes --update-actors manual
golem deploy --yes -u auto
```

This deploys the new component version **and** triggers an update for all existing actors of all affected components in one step.

### Other Deploy Strategies

| Flag | Description |
|------|-------------|
| `-u, --update-actors <MODE>` | Update existing actors with `auto` or `manual` mode |
| `--redeploy-actors` | Delete and recreate all existing actors (loses state) |
| `-r, --reset` | Deploy, then delete existing actors of the deployed components; their state is lost, and the environment is retained |

These flags are mutually exclusive — only one can be used at a time.

`--reset` does not clear domains, HTTP and MCP deployments, secrets, retry policies, plugins, or component revision history. The deployment still reconciles the manifest and can update these resources, including replacement of incompatible actor secrets. Actors are created again on invocation rather than recreated by the command.

## Method 2: Explicit Actor Update Command

Update a single actor to a specific (or the current deployed) component revision:

```shell
golem actor update <AGENT_ID> [MODE] [TARGET_REVISION]
```

### Arguments

| Argument | Description |
|----------|-------------|
| `<AGENT_ID>` | The actor address: a key (e.g., `Counter("my-counter")`), `Counter[<agent-id>]`, or a bare actor ID |
| `[MODE]` | `auto` (default) or `manual` |
| `[TARGET_REVISION]` | Target component revision number. Defaults to the current deployed revision if omitted. |

### Flags

| Flag | Description |
|------|-------------|
| `--await` | Wait for the update to complete before returning |
| `--disable-wakeup` | Do not wake up suspended actors; the update is applied next time the actor wakes up. The drain timeout and the cancellation requests of a manual update start then too |
| `--drain-timeout <DURATION>` | Manual updates only: how long the update waits for the actor to become idle before it fails, for example `30s` or `5m` (default `60s`) |
| `--cancel-in-flight` | Manual updates only: request the cancellation of every running invocation and its background work, so that the actor becomes idle |

### Examples

```shell
# Update to the current deployed revision with automatic mode (default)
golem actor update 'Counter("my-counter")'

# Update to the current deployed revision with manual (snapshot-based) mode
golem actor update 'Counter("my-counter")' manual

# Update to a specific revision
golem actor update 'Counter("my-counter")' auto 3

# Manual update of a busy actor: ask its running work to stop, and wait at most five minutes
golem actor update 'Counter("my-counter")' manual --drain-timeout 5m --cancel-in-flight

# Wait for the update to finish
golem actor update 'Counter("my-counter")' auto --await

# Don't wake suspended actors
golem actor update 'Counter("my-counter")' auto --disable-wakeup
```

## Method 3: Bulk Update All Actors of a Component

Update all existing actors belonging to a specific component:

```shell
golem component update-actors [OPTIONS] [COMPONENT_NAME]
```

### Arguments

| Argument | Description |
|----------|-------------|
| `[COMPONENT_NAME]` | Component to update actors for; selected based on the current directory if omitted |
| `-u, --update-mode <MODE>` | `auto` (default) or `manual` |
| `--await` | Wait for all updates to complete |
| `--disable-wakeup` | Do not wake up suspended actors |

### Examples

```shell
# Update all actors of a component
golem component update-actors my-component

# With manual mode
golem component update-actors my-component -u manual --await
```

## Method 4: Application-Level Bulk Update

Update all actors across all components in the current application:

```shell
golem update-actors [OPTIONS] [COMPONENT_NAME]...
```

### Arguments

| Argument | Description |
|----------|-------------|
| `[COMPONENT_NAME]...` | Optional filter to specific components (can be repeated); selected based on the current directory if omitted |
| `-u, --update-mode <MODE>` | `auto` (default) or `manual` |
| `--await` | Wait for all updates to complete |
| `--disable-wakeup` | Do not wake up suspended actors |

### Examples

```shell
# Update all actors in the application
golem update-actors

# Update only actors of specific components
golem update-actors comp-a comp-b -u manual
```

## Method 5: Programmatic Update (Actor-to-Actor)

An actor can trigger an update on another actor programmatically using the Golem host API:

```
update-agent(agent-id, target-revision, mode)
```

This is exposed in each SDK's host bindings. The function returns immediately — it does not wait for the update to complete.

## How Automatic Update Works

1. Admission records the target and an exact attempt identity.
2. When that request reaches the queue head, Golem selects an automatic snapshot record of the source revision: the last record, else the usable record before it. The record must be usable (confirmed, or without a filesystem snapshot name), not rejected, before any queued manual update, and without a filesystem snapshot name on an executor without filesystem snapshots. The target revision must be newer than the source revision. A record committed after admission is eligible. Golem durably records either that record, with its filesystem snapshot name, or full replay from the authoritative recovery baseline before executing the strategy, so restart reconstruction does not recompute the choice.
3. The worker is restarted promptly, including when an invocation is in flight. When the actor is loaded and the upload of its newest periodic snapshot is in progress, the actor first waits for that upload, so the update can use that snapshot. The wait ends at the operator's confirmation wait (60 seconds by default), at a terminal interrupt, at a stop of the actor, or when the executor retires the actor, for example when the actor moves to another executor. The wait does not shorten the time that the actor has to stop.
4. Golem restores the actor's files from the filesystem snapshot of the selected record (a record without a name gives the initial files of the source revision). The target loads the application snapshot of the same record and replays the committed history after it with the source revision's configuration and initial files. The replay can extend beyond the request entry because source work may finish while execution is stopping.
5. At the update point, Golem applies the initial files of the target revision, as a full replay does. A changed declaration of an initial file at a path that the actor wrote, changed or deleted fails the update.
6. Success is recorded only after replay validation and before target live effects continue. The selected record then becomes the authoritative recovery baseline. Every later start from it restores the same filesystem snapshot, and retention keeps that snapshot.
7. If the attempt fails, one failed outcome is recorded and the healthy source revision is reconstructed. In that attempt, Golem does not try an older snapshot or switch to full replay. A component service that does not answer, a temporary storage error, or no free memory on the executor writes no failed outcome: the start retries with the same record. A target revision that does not exist or that the component service refuses, or an initial file of the target that the blob storage refuses, fails the update with a code (see below). While the start replays the history, the actor keeps the status that it had before the restart. An idle actor stays `Idle`, so an interrupt during that replay is ignored: no `Interrupted` entry and no failed outcome are written, and the update completes without a resume. When the actor moves to another executor during the replay, that executor runs the attempt again. One case fails the start instead of the update: a full replay whose authoritative baseline cannot be restored fails the start of the actor with a visible cause.

`--await` waits for that terminal success or failure, including a repeated request for the same target. Reverting away an outcome while retaining the request makes the request pending and retryable again. Snapshot assistance bounds historical replay to the suffix after the selected snapshot; it does not guarantee a wall-clock update bound.

## Failure Codes

The details of a failed update start with a code for these causes. `golem actor get <AGENT_ID>` shows the details in the update history, and `golem actor oplog <AGENT_ID>` shows them on the `FAILED UPDATE` entry. The actor stays on its source revision.

| Code | Mode | Cause | What to do |
|------|------|-------|------------|
| `UPDATE_SNAPSHOT_UNAVAILABLE` | auto | The store lost the snapshot of the selected record; Golem rejects the record | Request the update again; Golem uses an earlier snapshot or a full replay |
| `UPDATE_SNAPSHOT_INCOMPATIBLE` | auto | The target could not load the selected snapshot, or the replay after it diverged | Request the update again; the same target from the same source then replays the full history; if that fails too, use `manual` |
| `UPDATE_REPLAY_FAILED` | auto | The full replay (from the authoritative baseline or from the start) failed on the target, also a divergence at a host call or a missing snapshot of the baseline; the actor runs on its source revision | Use `manual` |
| `update-drain-timeout` | manual | The actor did not become idle within the drain timeout | Request the update again with a longer `--drain-timeout` or with `--cancel-in-flight` |
| `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS` | manual | The executor has no filesystem snapshots, and the actor's files differ from its initial files | Run the update on an executor with filesystem snapshots |
| `UPDATE_SNAPSHOT_UNAVAILABLE` | manual | The store lost the filesystem snapshot of the manual update | Request the manual update again; it takes a new snapshot |
| `UPDATE_RESTORE_NEEDS_FILESYSTEM_SNAPSHOTS` | auto, manual | The update needs a filesystem snapshot, and the executor has no filesystem snapshots | Run the update on an executor with filesystem snapshots |
| `UPDATE_SNAPSHOT_RESTORE_FAILED` | auto, manual | The filesystem snapshot did not restore on this executor, or its local disk is full | Request the update again (after the disk has space) |
| `UPDATE_BLOB_STORAGE_REFUSED` | auto, manual | At the update point, the blob storage refused the executor a read of an initial file of the target, for example access denied or a missing bucket; the text names the refusal | Fix the blob storage, then request the update again |
| `UPDATE_TARGET_NOT_FOUND` | auto, manual | The target revision does not exist | Request an update to an existing revision |
| `UPDATE_TARGET_REFUSED` | auto, manual | The component service refused the target revision; the text names the kind | Check the executor's access to the component service and the target revision, then request the update again |

Other failures, such as a change of the actor mode, a conflict of the initial files, or a failed check of the actor's files for a manual update on an executor without filesystem snapshots, have no code; the details give the cause.

## How Manual (Snapshot-Based) Update Works

1. From its acceptance, the update stops the start of every other invocation, also of those that were already pending, and waits until the running invocations and their background work end. New calls stay pending meanwhile. If the actor is not idle within the drain timeout, the update fails with `update-drain-timeout`, and the actor goes on with the old version.
2. Once the actor is idle, the **old** component version's `save-snapshot` export is called, which serializes the actor's current state into a fresh byte payload with a MIME type. Golem also takes a filesystem snapshot of the actor's files and waits for its upload. On an executor without filesystem snapshots, the update works only while the actor's files are its initial files; otherwise it fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`.
3. The actor is restarted with the **new** component version. Golem restores the actor's files from that filesystem snapshot and applies the initial files of the new version. A changed declaration of an initial file at a path that the actor wrote, changed or deleted fails the update.
4. The new version's `load-snapshot` export is called with the fresh snapshot payload.
5. If `load-snapshot` returns `Ok`, the actor continues with the new version.
6. If `load-snapshot` returns `Err`, the update fails and the actor reverts to the old version.

To implement manual updates, the component must export the `save-snapshot` and `load-snapshot` WIT interfaces. Each SDK provides helpers for this — see the language-specific `golem-custom-snapshot-*` skills for implementation details.

Go actors cannot take a manual update yet: the Go runtime reads its environment through a durable host call when it starts, before the snapshot loads, and the executor rejects the pending update. Use automatic updates for Go actors; snapshot-based recovery works.
