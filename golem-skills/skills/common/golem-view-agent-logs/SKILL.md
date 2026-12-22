---
name: golem-view-agent-logs
description: "Viewing actor (agent) logs and output. Use when streaming actor stdout/stderr/log channels, reading the recorded output of an unloaded or failed actor, or understanding how to observe actor output."
---

# Viewing Actor Logs

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## `actor invoke` — Log Streaming During Invocation

By default, `actor invoke` streams the actor's stdout, stderr, and log channels live while the invocation runs:

```shell
golem actor invoke <AGENT_ID> <FUNCTION_NAME> [ARGUMENTS...]
```

### Streaming flags

| Flag | Description |
|------|-------------|
| `--no-stream` / `-n` | Disable live streaming entirely — only print the invocation result |
| `--stream-no-log-level` | Hide log levels (e.g. `INFO`, `ERROR`) from text streamed output. Structured formats still include `level`. |
| `--stream-no-timestamp` | Hide timestamps from text streamed output. Structured formats still include `timestamp`. |
| `--logs-only` | Only show entries coming from the actor — suppress invocation markers and stream status messages/events. |

These flags can be appended to any `actor invoke` command. For the invocation syntax itself (actor ID, function name, arguments), refer to the language-specific invocation skills.

### Structured Streaming Output

Streaming commands emit multiple structured output documents, one document per event. For JSON and YAML, parse stdout as a sequence of documents, not as one array or object.

When `golem` or `golem-cli` is run with `--format toon`, structured stdout is emitted as a sequence of framed TOON documents:

```text
@toon
<one TOON document>
@end
```

Parse stdout by splitting on exact `@toon` and `@end` marker lines. The content between them is one TOON document. In non-text formats, stderr may contain progress or diagnostic text and should not be parsed as the structured payload.

Stream events use `$type: "agent.stream"` and a rich event shape with common fields such as `timestamp`, `kind`, `level`, `context`, and `message`. Actor-facing code should branch on `kind` rather than parsing the message text. Typical `kind` values include `log`, `stdout`, `stderr`, `stream-closed`, `stream-error`, `invocation-started`, `invocation-finished`, and `missed-messages`.

Events that an invocation produced carry `invocationId`, in the form `<agent-id>.<uuid>`. Use it to tell the output of overlapping or nested invocations apart. Constructor stdout, stderr, and log output carries the constructor invocation ID. Output written during component bootstrap or snapshot save/load remains outside an invocation and has no `invocationId`. Text output prints the invocation ID before each `stdout`, `stderr` and `log` line, except with `--logs-only`.

`--stream-no-log-level` and `--stream-no-timestamp` affect only text output. In structured formats (`json`, `yaml`, `toon`), `level` and `timestamp` fields are always present for reliable parsing.

### Examples

Disable streaming and only get the result:
```shell
golem actor invoke ... --no-stream
```

Clean log output without timestamps or levels:
```shell
golem actor invoke ... --stream-no-timestamp --stream-no-log-level
```

Show only actor-emitted output:
```shell
golem actor invoke ... --logs-only
```

## `actor stream` — Live Stream an Actor's Output

Connect to a running actor and live stream its stdout, stderr, and log channels via WebSocket. The stream reconnects automatically if the connection drops.

```shell
golem actor stream <AGENT_ID>
```

This is useful for observing an actor that is already running or will be invoked separately.

### Flags

| Flag | Description |
|------|-------------|
| `--stream-no-log-level` | Hide log levels from text output. Structured formats still include `level`. |
| `--stream-no-timestamp` | Hide timestamps from text output. Structured formats still include `timestamp`. |
| `--logs-only` | Only show actor-emitted entries, suppress invocation markers and stream status messages/events. |

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

### Examples

Stream all output from an actor:
```shell
golem actor stream <AGENT_ID>
```

Stream only actor logs without decorations:
```shell
golem actor stream <AGENT_ID> --stream-no-timestamp --stream-no-log-level --logs-only
```

## `actor log` — Read an Actor's Recorded Output

The oplog records the actor's stdout, stderr, and log channels. `actor log` reads this recorded output from the start of the oplog that the server still keeps, and exits. The read does not load the actor, so it also works for an actor that is unloaded or failed, and it shows the output from before an unload, which `actor stream` no longer has.

```shell
golem actor log <AGENT_ID>
```

The read stops at the end of the oplog when it started; use `actor stream` to follow new output.

### Flags

| Flag | Description |
|------|-------------|
| `--page` | Read one page of the recorded output and print it as one `agent.log-page` document, with the `cursor` of the next page. |
| `--cursor <CURSOR>` | With `--page`: read the page after the page that gave this cursor. Pass the cursor back unchanged. |

A page can end early when the server's scan budget ends the read, so a page with a `cursor` can have fewer entries, or none. Keep reading until a page has no `cursor`.

### Text Output

The text output shows the recorded output as `actor stream` shows it. It joins the writes of an invocation to stdout, and to stderr, into lines, and shows each line with the invocation that wrote it. Background work that an invocation left running keeps that invocation: a line that it writes after the invocation returned names that invocation, also while another invocation runs or while none runs. `actor stream` shows each write with the invocation that runs at that moment, or with none, so a recorded line can name a different invocation than the live stdout of the same moment. A line shows when a write ends it, so it can show after output that the actor wrote later. A line that no write ends shows before an omitted entry and at the end of the read. With `--page`, the command joins only the writes of the page.

### Structured Output

Without `--page`, the command emits one `agent.log` document per recorded write or log record, in the order the actor wrote them. Each document has `oplogIndex`, `timestamp`, `kind` (`stdout`, `stderr`, `log`, or `omitted`), `level`, `context`, `message`, and `invocationId` when an invocation wrote the entry. With `--page`, it emits one `agent.log-page` document with `entries` (the `agent.log` documents of the page) and, when more output follows, `cursor`.

An entry that is too large for a page has `kind: "omitted"`, its `oplogIndex` and its `size`. Read it in full with `golem actor oplog <AGENT_ID> --from <oplogIndex>`, which needs the permission to read the oplog.

### Examples

Read all recorded output of a failed actor:
```shell
golem actor log <AGENT_ID>
```

Read the recorded output page by page as JSON:
```shell
golem --format json actor log <AGENT_ID> --page
golem --format json actor log <AGENT_ID> --page --cursor '<cursor-of-previous-page>'
```
