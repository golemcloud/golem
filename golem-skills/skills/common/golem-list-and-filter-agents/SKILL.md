---
name: golem-list-and-filter-agents
description: "Listing and querying actors (agents) with filters. Use when listing all actors, filtering actors by key, actor ID, status, revision, creation time, or environment variables, or paginating through actor results."
---

# Listing and Filtering Actors

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## `agent list` — List All Actors

```shell
golem actor list
```

Lists actors across all deployed components in the current application. The output includes each actor's actor ID, actor type, key (for keyed actors), component, status, and revision.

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

Use `--filter` to filter actors by metadata properties. The simplest filter has the format `property comparator value`. Multiple `--filter` flags are combined with AND logic.

One filter can also combine conditions with `and`, `or`, `not` and parentheses. `not` binds tightest, then `and`, then `or`; keywords are case-insensitive:

```shell
golem actor list --filter '(status = Failed or status = Retrying) and not env.MODE = test'
```

A value needs double quotes when it contains whitespace outside parentheses, starts with `(` or `"`, or has unbalanced parentheses or quotes. Inside quotes, write `\"` for a quote and `\\` for a backslash. Keys such as `CounterAgent("a b", 2)` need no extra quotes:

```shell
golem actor list --filter 'key = CounterAgent("a b", 2)'
golem actor list --filter 'key startswith "CounterAgent("'
```

#### Filterable Properties

| Property | Comparators | Example |
|----------|------------|---------|
| `key` | `=`, `!=`, `like`, `notlike`, `startswith` | `--filter "key = CounterAgent(\"c1\")"` |
| `id` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "id = 00000007-0000-8000-8000-000000000001"` |
| `status` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "status = Running"` |
| `revision` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "revision >= 2"` |
| `mode` | `=`, `!=` | `--filter "mode = ephemeral"` |
| `created_at` | `=`, `!=`, `>`, `>=`, `<`, `<=` | `--filter "created_at > 2025-01-01T00:00:00Z"` |
| `env.<VAR>` | `=`, `!=`, `like`, `notlike`, `startswith` | `--filter "env.MODE = production"` |
| `config.<PATH>` | `=`, `!=`, `like`, `notlike`, `startswith` | `--filter "config.db.host = localhost"` |

`key` compares the canonical key text `Type(parameters)` of a keyed actor; an actor without a key never matches it. `id` compares the actor ID, a UUID.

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

#### Numeric/Ordinal Comparators (for `id`, `status`, `revision`, `created_at`)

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
golem actor list --filter "status = Running" --filter "key like counter"
```

### Pagination

Use `--max-count` to limit the number of results and `--scan-cursor` to paginate:

```shell
golem actor list --max-count 10
golem actor list --max-count 10 --scan-cursor '<cursor-from-previous-output>'
```

The cursor is an opaque value returned in the output when there are more results. Pass it back unchanged in the next call to get the next page.

> **Note**: `--max-count` applies to each listed actor type. One cursor covers every listed actor type, so pass it back with the same actor type or component selection; the next page continues each type that still has more results.

Use `--page` to read one page across all selected components and their actor types, in name order. A page has at most `--max-count` actors (default 50). The output has a `cursor` when there can be more actors; pass it back unchanged as `--scan-cursor` with `--page`, and stop when `cursor` is null. One page shares one scan budget of the server across its actor types: it makes at most the server's configured number of page calls, each with a share of the budget, within the server's scan time. So a page can have fewer actors, or none, and still have a cursor. A page is not retried: if a page fails, read it again with the same cursor.

```shell
golem --format json agent list --page --max-count 10
golem --format json agent list --page --max-count 10 --scan-cursor '<cursor-of-previous-page>'
```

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

> **Note**: `--refresh` conflicts with `--scan-cursor` and `--page`, and cannot be combined with structured formats such as `--format json`, `--format yaml`, or `--format toon`.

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

Find keyed actors by key pattern:
```shell
golem actor list --filter "key like test"
```

List actors with a specific environment variable value:
```shell
golem actor list --filter "env.MODE = production"
```

Combine filters (AND logic):
```shell
golem actor list --filter "status = Idle" --filter "revision >= 2"
```
