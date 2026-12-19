---
name: golem-list-and-filter-agents
description: "Listing and querying actors (agents) with filters. Use when listing all actors, filtering actors by name, status, revision, creation time, or environment variables, or paginating through actor results."
---

# Listing and Filtering Actors

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## `agent list` — List All Actors

```shell
golem actor list
```

Lists actors across all deployed components in the current application. The output includes each actor's name, component, status, and revision.

By default only durable actors are listed. Use `--mode ephemeral` or `--mode all` to include ephemeral actors (`--mode` is ignored when a `mode` filter is passed via `--filter`).

### Filtering by Actor Type

Pass an actor type name as a positional argument to list only actors of that type:

```shell
golem actor list CounterAgent
```

### Filtering by Component

Use `--component-name` to list actors belonging to a specific component:

```shell
golem actor list --component-name my-component
```

> **Note**: `--component-name` and the actor type name positional argument are mutually exclusive.

### Property-Based Filters (`--filter`)

Use `--filter` to filter actors by metadata properties. Each filter has the format `property comparator value`. Multiple `--filter` flags are combined with AND logic.

#### Filterable Properties

| Property | Comparators | Example |
|----------|------------|---------|
| `name` | `=`, `!=`, `like`, `notlike`, `startswith` | `--filter "name = CounterAgent(\"c1\")"` |
| `status` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "status = Running"` |
| `revision` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "revision >= 2"` |
| `mode` | `=`, `!=` | `--filter "mode = ephemeral"` |
| `created_at` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "created_at > 2025-01-01T00:00:00Z"` |
| `env.<VAR>` | `=`, `!=`, `like`, `notlike`, `startswith` | `--filter "env.MODE = production"` |

#### Actor Status Values

Valid status values: `Running`, `Idle`, `Suspended`, `Interrupted`, `Retrying`, `Failed`, `Exited`.

#### String Comparators

| Comparator | Aliases | Description |
|-----------|---------|-------------|
| `=` | `==`, `equal`, `eq` | Exact match |
| `!=` | `notequal`, `ne` | Not equal |
| `like` | — | Contains substring |
| `notlike` | — | Does not contain substring |
| `startswith` | — | Starts with prefix |

#### Numeric/Ordinal Comparators (for `status`, `revision`, `created_at`)

| Comparator | Aliases | Description |
|-----------|---------|-------------|
| `=` | `==`, `equal`, `eq` | Equal |
| `!=` | `notequal`, `ne` | Not equal |
| `>` | `greater`, `gt` | Greater than |
| `>=` | `greaterequal`, `ge` | Greater than or equal |
| `<` | `less`, `lt` | Less than |
| `<=` | `lessequal`, `le` | Less than or equal |

### Combining Filters

Multiple `--filter` flags are combined with AND:

```shell
golem actor list --filter "status = Running" --filter "name like counter"
```

### Pagination

Use `--max-count` to limit the number of results and `--scan-cursor` to paginate:

```shell
golem actor list --max-count 10
golem actor list --max-count 10 --scan-cursor '<cursor-from-previous-output>'
```

The cursor is an opaque value returned in the output when there are more results. Pass it back unchanged in the next call to get the next page.

> **Note**: `--scan-cursor` requires a single component to be selected (either via `--component-name` or by being in a single-component application directory).

### Precise Mode

Use `--precise` to query the most up-to-date status for each actor (slightly slower):

```shell
golem actor list --precise
```

### Watch Mode (`--refresh`)

Use `--refresh` to continuously refresh the actor list on screen. Refresh mode is interactive and only supports text output.

```shell
golem actor list --refresh           # Default 400ms interval
golem actor list --refresh=1000      # Custom 1-second interval
```

> **Note**: `--refresh` conflicts with `--scan-cursor` and cannot be combined with structured formats such as `--format json`, `--format yaml`, or `--format toon`.

## Examples

List all actors:
```shell
golem actor list
```

List only running actors:
```shell
golem actor list --filter "status = Running"
```

List actors of a specific type:
```shell
golem actor list CounterAgent
```

Find actors by name pattern:
```shell
golem actor list --filter "name like test"
```

List actors with a specific environment variable value:
```shell
golem actor list --filter "env.MODE = production"
```

Combine filters (AND logic):
```shell
golem actor list --filter "status = Idle" --filter "revision >= 2"
```
