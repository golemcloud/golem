---
name: golem-add-initial-files
description: "Adding initial files to Golem actor (agent) filesystems via the `files:` section in `golem.yaml`. Use when provisioning local or remote files into an actor's virtual filesystem, setting read-only / read-write permissions, or configuring file mounts at the component, actor, template, or preset level."
---

# Adding Initial Files to Golem Actor Filesystems

Initial files (IFS — Initial File System) provision files into an actor's virtual filesystem when it starts. Files are defined in the application manifest (`golem.yaml`) and uploaded to the Golem registry during `golem deploy`. They follow the same **cascade property system** as environment variables.

## File Entry Structure

Each file entry has three fields:

```yaml
files:
  - sourcePath: ./data/config.json       # local path (relative to golem.yaml) or URL
    targetPath: /etc/app/config.json      # absolute path inside the actor filesystem
    permissions: read-only                # optional: read-only (default) or read-write
```

- **`sourcePath`** — the source of the file content. Can be:
  - A **relative local path** (resolved relative to the `golem.yaml` file location)
  - An **absolute local path**
  - An **HTTP/HTTPS URL** to download the file from a remote server
  - A **local directory** — all files in the directory are recursively included, preserving the directory structure under `targetPath`
- **`targetPath`** — the absolute path where the file appears inside the actor's WASI filesystem. Must start with `/`.
- **`permissions`** — optional. Either `read-only` (default) or `read-write`.

## Cascade Hierarchy (Most General → Most Specific)

```
componentTemplates (including their selected presets)
  → components (including their selected presets)
  → agents (including their selected presets)
```

Each level can define `files` (a list of file entries) and `filesMergeMode` (how to combine with the parent level). More specific levels are applied on top of less specific ones.

Presets apply within their owning layer. Golem resolves the base component, including its template and component presets, before applying actor overrides and actor presets.

## 1. Component Template Level

Define shared initial files for all components that use a template:

```yaml
componentTemplates:
  my-template:
    files:
      - sourcePath: ./shared/defaults.conf
        targetPath: /etc/app/defaults.conf
```

All components referencing `my-template` via `templates: [my-template]` inherit these files.

## 2. Component Level

Define or add initial files for a specific component:

```yaml
components:
  my-ns:my-component:
    templates: [my-template]
    files:
      - sourcePath: ./component-data/schema.sql
        targetPath: /data/schema.sql
```

By default, these files are **appended** to any files inherited from the template.

## 3. Actor Type Level

Define initial files for a specific actor type within a component:

```yaml
agents:
  MyAgent:
    files:
      - sourcePath: ./agent-config/settings.toml
        targetPath: /etc/agent/settings.toml
        permissions: read-write
```

## 4. Preset Level (Component and Actor)

Both components and actors support **presets** that can add or override initial files. Presets are selected at build/deploy time.

### Component preset:

```yaml
components:
  my-ns:my-component:
    files:
      - sourcePath: ./data/base-config.json
        targetPath: /etc/app/config.json
    presets:
      debug:
        fast: true
        default: true
        files:
          - sourcePath: ./data/debug-config.json
            targetPath: /etc/app/debug.json
```

### Actor preset:

```yaml
agents:
  MyAgent:
    files:
      - sourcePath: ./agent-data/prod.env
        targetPath: /etc/agent/env
    presets:
      debug:
        default: true
        filesMergeMode: replace
        files:
          - sourcePath: ./agent-data/debug.env
            targetPath: /etc/agent/env
```

## Complete Multi-Level Example

```yaml
componentTemplates:
  shared:
    files:
      - sourcePath: ./shared/ca-certificates.pem
        targetPath: /etc/ssl/certs/ca-certificates.pem

components:
  my-ns:my-component:
    templates: [shared]
    files:
      - sourcePath: ./data/schema.sql
        targetPath: /data/schema.sql
    presets:
      debug:
        fast: true
        default: true
        files:
          - sourcePath: ./data/debug-seed.sql
            targetPath: /data/seed.sql

agents:
  MyAgent:
    files:
      - sourcePath: ./agent-config/
        targetPath: /etc/agent/config/
        permissions: read-write
    presets:
      debug:
        default: true
        files:
          - sourcePath: ./agent-config/debug-overrides.toml
            targetPath: /etc/agent/config/overrides.toml
```

With the `debug` preset, the final resolved files for `MyAgent` would include:

| Target Path | Source | Level |
|---|---|---|
| `/etc/ssl/certs/ca-certificates.pem` | `./shared/ca-certificates.pem` | componentTemplates.shared |
| `/data/schema.sql` | `./data/schema.sql` | components.my-ns:my-component |
| `/data/seed.sql` | `./data/debug-seed.sql` | components.my-ns:my-component.presets.debug |
| `/etc/agent/config/*` | `./agent-config/` (directory) | actors.MyAgent |
| `/etc/agent/config/overrides.toml` | `./agent-config/debug-overrides.toml` | actors.MyAgent.presets.debug |

## Merge Modes

By default, files from child levels are **appended** to the parent list. You can change this per level with `filesMergeMode`:

| Mode | Behavior |
|---|---|
| `append` | **(default)** Add this level's files after the parent's files |
| `prepend` | Add this level's files before the parent's files |
| `replace` | Discard all parent files, use only this level's files |

### Example: Replace all inherited files

```yaml
agents:
  MyAgent:
    filesMergeMode: replace
    files:
      - sourcePath: ./only-this-file.txt
        targetPath: /data/only-this.txt
```

`prepend` changes list order, not target priority. Duplicate target paths fail validation; use `replace` to discard inherited entries rather than adding another entry at the same target.

### Example: Prepend files

```yaml
agents:
  MyAgent:
    filesMergeMode: prepend
    files:
      - sourcePath: ./priority-config.json
        targetPath: /etc/priority.json
```

## Source Types

### Local files

Relative paths are resolved from the directory containing `golem.yaml`:

```yaml
files:
  - sourcePath: ./data/config.json
    targetPath: /etc/app/config.json
```

### Local directories

If `sourcePath` points to a directory, all files are included recursively. The directory structure is preserved under `targetPath`:

```yaml
files:
  - sourcePath: ./static-assets/
    targetPath: /var/www/static/
```

For example, if `./static-assets/` contains `index.html` and `css/style.css`, the actor filesystem will have `/var/www/static/index.html` and `/var/www/static/css/style.css`.

### Remote files (HTTP/HTTPS)

Download files from a URL at deploy time:

```yaml
files:
  - sourcePath: https://example.com/data/model.bin
    targetPath: /data/model.bin
```

Remote sources are downloaded and hashed during `golem deploy`. Only single files are supported for remote sources (not directories).

## File Permissions

Each file can be marked as `read-only` (default) or `read-write`:

```yaml
files:
  - sourcePath: ./config.json
    targetPath: /etc/app/config.json
    permissions: read-only          # actor can only read this file

  - sourcePath: ./scratch/workspace
    targetPath: /tmp/workspace
    permissions: read-write         # actor can read and write this file
```

When a directory source is used, the permission setting applies to all files within that directory.

## Important Notes

- **Target paths must be unique** — if two file entries resolve to the same target path, deployment fails with a validation error.
- **`/etc/<name>/` is reserved** for the actor type or function with that name. An actor type `MyAgent` cannot have an initial file at or below `/etc/MyAgent`; deployment fails with a validation error. `MyAgent` can have files in any other directory of `/etc`.
- **`/tmp/<function>/` and `/mnt/<function>/` are also reserved for a function.** A function `grep` cannot have an initial file at or below `/tmp/grep`, `/etc/grep` or `/mnt/grep`. It also cannot have a file with the exact path `/tmp`, `/etc` or `/mnt`, because a function call always has a directory there.
- A function call has its own `/tmp/<function>/`, `/etc/<function>/` and `/mnt/<function>/` directories. It does not see the initial files that the actor has there.
- Files are content-addressed. The executor populates actor filesystems by copying, cloning, or reflinking files as supported by the filesystem, not by sharing hardlinks.
- The worker executor downloads initial files when needed. Its weak-reference cache can reuse a file while a live cache entry retains it; it does not guarantee reuse across subsequent starts.
- The initial-file cache has no dedicated configurable disk-space cap.
- Initial files are **not** passed per actor instance at creation time via `golem actor create`. They are defined at the actor type level in the manifest and applied to all instances of that type.

## Initial Files, Updates and Snapshots

- When an actor updates to a new component revision, Golem applies the initial files of the target revision at the update point. If the target revision changes the declaration of an initial file at a path where the actor wrote, changed or deleted a file, the update fails, and the actor stays on its current revision.
- On an executor without filesystem snapshots, Golem takes snapshots of an actor only while its files are exactly its initial files. A `read-write` initial file counts as a change, also when the actor does not write to it. Such an actor then takes no automatic snapshots and recovers by a replay, and a snapshot-based manual update fails with `UPDATE_NEEDS_FILESYSTEM_SNAPSHOTS`. Use `read-only` initial files where the actor does not need to write.

## Summary of All Methods

| Method | Scope | Where |
|---|---|---|
| `componentTemplates.*.files` | All components using the template | `golem.yaml` |
| `components.*.files` | Single component, all its actors | `golem.yaml` |
| `agents.*.files` | Single actor type | `golem.yaml` |
| `*.presets.*.files` | Component or actor preset | `golem.yaml` |
| `filesMergeMode` | Controls merge at any level | `golem.yaml` |
