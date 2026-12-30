---
name: golem-deploy
description: "Deploying a Golem application. Use when asked to deploy actors (agents) to a Golem server, update running actors, or troubleshoot deployment issues."
---

# Deploying a Golem Application with `golem deploy`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem deploy --yes
```

Run this from the application root directory (where the root `golem.yaml` is located). It automatically builds all components (with up-to-date checks), uploads them to the configured Golem server, and creates or updates the deployment. **Always pass `--yes`** to avoid interactive prompts.

## What `golem deploy` Does

1. **Builds** — automatically builds all components if needed, with proper up-to-date checks (same as `golem build`).
2. **Stages** — compares local component artifacts with what is currently deployed on the server.
3. **Uploads** — pushes new or changed component versions to the server.
4. **Deploys** — activates the uploaded components so actors can be created and invoked.

Existing running actors are **not affected** by default — they continue running with their previous component version. Use `--update-actors` or `--redeploy-actors` to change this behavior.

## Available Options

| Option | Description |
|--------|-------------|
| `--plan` | Plan without applying deployment changes or post-deploy actions; builds, local fixes, and creation of a missing application or environment can still run |
| `--full-diff` | Show the full deployment and environment setup diff instead of only changed entries |
| `--version <VERSION>` | Roll the environment back to the deployment with this version label (see `golem-rollback`) |
| `--revision <REVISION>` | Roll the environment back to the deployment with this revision (see `golem-rollback`) |
| `--force-build` | Skip modification-time based up-to-date checks |
| `-u, --update-actors <MODE>` | Update existing actors: `automatic` or `manual` |
| `--redeploy-actors` | Delete and recreate existing actors |
| `-r, --reset` | Deploy, then delete existing actors of the deployed components; their state is lost, and the environment is retained |
| `-P, --preset <PRESET>` | Select custom component presets |
| `-Y, --yes` | Non-interactive mode — **always use this flag** |

### Environment Selection

| Option | Description |
|--------|-------------|
| `-E, --environment <NAME>` | Select a Golem environment by name |
| `-L, --local` | Use `local` environment or profile |
| `-C, --cloud` | Use `cloud` environment or profile |
| `--profile <PROFILE>` | Select a Golem profile by name |

## Deployment Strategies

### Fresh deployment

```shell
golem deploy --yes
```

Builds, uploads, and activates all components. Actors are created on first invocation.

### Iterative development (recommended)

```shell
golem deploy --yes --reset
```

Deploys, then deletes existing actors of the deployed components, even if the deployment is already up to date. Their state is lost. Actors are created again on invocation rather than recreated by the command. Use this when iterating on code changes — without it, existing actor instances keep running with the old component version.

`--reset` retains the environment. It does not clear domains, HTTP and MCP deployments, secrets, retry policies, plugins, or component revision history. The deployment still reconciles the manifest and can update these resources. Reset also permits incompatible component configuration changes and replacement of incompatible actor secrets; it does not create a new environment.

### Update running actors in-place

```shell
golem deploy --yes --update-actors automatic
```

Updates existing actors to the new component version automatically. Suspended actors are woken up, and the command waits until the updates complete.

### Preview changes without applying

```shell
golem deploy --yes --plan
```

Shows what would be deployed without applying deployment changes or post-deploy actions. This is not read-only: builds and local dependency/configuration fixes can still run, and `--yes` accepts those fixes. Target resolution runs before the plan guard and can create a missing application or environment on the server. Account for these setup writes before previewing against a new target.

## Common Deployment Errors

- **Build failure**: fix the build errors reported in the output — `golem deploy` runs the build automatically.
- **Server not reachable**: ensure the Golem server is running and accessible at the configured address.
- **Port conflict**: if deploying locally, make sure no other process is using the Golem server ports.
- **Version-related errors** (`tagPattern` required, working tree dirty, version already exists): see `golem-deployment-version`.

## Related Skills

- Load `golem-deployment-version` for the logical version attached to each deployment (git/static/env source, `versionCheck`).
- Load `golem-rollback` for reverting to a previous deployment.
- Load `golem-profiles-and-environments` for selecting deployment targets.
