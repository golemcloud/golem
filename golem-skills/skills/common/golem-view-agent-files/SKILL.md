---
name: golem-view-agent-files
description: "Listing files in an actor's (agent's) virtual filesystem. Use when browsing or inspecting files stored by a running actor instance."
---

# Viewing Actor Files

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

## `agent files` — List Files in an Actor's Directory

```shell
golem actor files <AGENT_ID> [PATH] [--latest]
```

Lists the files and directories in the given actor's virtual filesystem. If `[PATH]` is omitted it defaults to `/` (the root directory).

A loaded actor lists its live directory. An unloaded or failed actor lists the directory of its newest filesystem snapshot, without a start of the actor, and `agent file-contents` reads each listed file from the same snapshot. A snapshot listing leaves out symbolic links, and a read-only initial file that the snapshot leaves out has the modification time 0. An unloaded actor without a snapshot is loaded and lists its live directory. A failed actor without a snapshot gives the error `AGENT_FILES_NOT_RECONSTRUCTIBLE`. A never-live actor, such as a sandbox fork, lists like a failed actor, without a start.

Each listed name is in its escaped form, and `agent files` and `agent file-contents` take a path in the same form: `\\` is a backslash, `\*` is an asterisk, `\n` is a newline, `\t` is a tab, and `\xNN` is one byte of another control character or of a name that is not UTF-8. For example, the file `a*b.log` lists as `a\*b.log`, and a name with a backslash, such as `a\b`, lists as `a\\b`. A path in another form, such as one with an unescaped `*`, gives a validation error. A name that is not UTF-8 lists, but no read can name it. A filesystem permission names the escaped path: a grant on `/logs/a\*b.log` allows the read of that one file, and `*` and `**` stay wildcards.

### Arguments

| Argument | Description |
|----------|-------------|
| `<AGENT_ID>` | The actor to inspect, e.g. `CounterAgent("c1")` |
| `[PATH]` | Directory path to list (default: `/`) |
| `--latest` | Load an unloaded actor and list its live directory instead of its newest snapshot. A failed or never-live actor still lists the directory of its newest snapshot. |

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

Structured output uses `$type: "agent.files"` and reports `source` and `nodes`. The `source` is `{"kind": "live"}` for the live directory, or `{"kind": "snapshot", "oplogIndex": N}` for the directory of the filesystem snapshot at oplog index `N`.

## `agent file-contents` — Download a File from an Actor

```shell
golem actor file-contents <AGENT_ID> <PATH> [--output <LOCAL_FILE|->] [--latest]
```

Downloads one file from the actor's virtual filesystem and saves it to the host filesystem.

A loaded actor gives its live file. An unloaded or failed actor gives the file of its newest filesystem snapshot, without a start of the actor. An unloaded actor without a snapshot is loaded and gives its live file. A failed actor without a snapshot gives the error `AGENT_FILES_NOT_RECONSTRUCTIBLE`. A never-live actor, such as a sandbox fork, reads like a failed actor, without a start. The native macOS local server enables filesystem snapshots by default; elsewhere they are off by default, and the operator of the executor turns them on.

### Arguments

| Argument | Description |
|----------|-------------|
| `<AGENT_ID>` | The actor to inspect, e.g. `CounterAgent("c1")` |
| `<PATH>` | Absolute file path inside the actor filesystem, e.g. `/data/log.txt` |
| `--output <LOCAL_FILE>` | Local host path to write. Use `-` to stream raw bytes to stdout. If omitted, the file is saved in the current directory under the escaped text after the last `/` of `<PATH>`, on every OS: `/logs/a\*b.log` saves as `a\*b.log`. On Windows a backslash separates paths, so a name with one fails and needs `--output`. If `<PATH>` has no file name, the file is saved as `output.bin`. |
| `--latest` | Load an unloaded actor and read its live file instead of its newest snapshot. A failed or never-live actor still gives the file of its newest snapshot. |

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
golem --format json agent file-contents 'CounterAgent("c1")' /data/log.txt --output ./downloads/counter.log
```

Structured output uses `$type: "agent.file-contents"` and reports fields such as `saved`, `outputPath`, `bytes`, and `source`. The `source` is `{"kind": "live"}` for the live file, or `{"kind": "snapshot", "oplogIndex": N}` for the file of the filesystem snapshot at oplog index `N`. The file bytes are written to the host file, not embedded in the structured output document.
