---
name: golem-view-agent-files
description: "Listing files in an actor's (agent's) virtual filesystem. Use when browsing or inspecting files stored by a running actor instance."
---

# Viewing Actor Files

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `actor files` — List Files in an Actor's Directory

```shell
golem actor files <AGENT_ID> [PATH]
```

Lists the files and directories in the given actor's virtual filesystem. If `[PATH]` is omitted it defaults to `/` (the root directory).

### Arguments

| Argument | Description |
|----------|-------------|
| `<AGENT_ID>` | The actor to inspect, e.g. `CounterAgent("c1")` |
| `[PATH]` | Directory path to list (default: `/`) |

### Examples

List everything under the root directory:
```shell
golem actor files 'CounterAgent("c1")'
```

List files in a specific subdirectory:
```shell
golem actor files 'CounterAgent("c1")' /data
```

Get output as JSON:
```shell
golem actor files 'CounterAgent("c1")' --format json
```

## `actor file-contents` — Download a File from an Actor

```shell
golem actor file-contents <AGENT_ID> <PATH> [--output <LOCAL_FILE|->]
```

Downloads one file from the actor's virtual filesystem and saves it to the host filesystem.

### Arguments

| Argument | Description |
|----------|-------------|
| `<AGENT_ID>` | The actor to inspect, e.g. `CounterAgent("c1")` |
| `<PATH>` | Absolute file path inside the actor filesystem, e.g. `/data/log.txt` |
| `--output <LOCAL_FILE>` | Local host path to write. Use `-` to stream raw bytes to stdout. If omitted, the file is saved in the current directory using the guest file basename, or `output.bin` if no basename is available. |

### Examples

Save `/data/log.txt` as `./log.txt` in the current directory:
```shell
golem actor file-contents 'CounterAgent("c1")' /data/log.txt
```

Save to an explicit local path:
```shell
golem actor file-contents 'CounterAgent("c1")' /data/log.txt --output ./downloads/counter.log
```

Stream the raw bytes to stdout (progress messages remain on stderr):

```shell
golem actor file-contents 'CounterAgent("c1")' /data/log.txt --output -
```

Get machine-readable metadata about the saved file:
```shell
golem --format json actor file-contents 'CounterAgent("c1")' /data/log.txt --output ./downloads/counter.log
```

Structured output uses `$type: "agent.file-contents"` and reports fields such as `saved`, `outputPath`, and `bytes`. The file bytes are written to the host file, not embedded in the structured output document.
