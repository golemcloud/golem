---
name: golem-debug-agent-history
description: "Querying the operation log. Use when dumping or searching the oplog, reading the timeline of an actor (agent) or of an invocation, comparing two actors or two invocations, debugging actor behavior from its recorded history, or exporting an obfuscated oplog for a bug report."
---

# Debugging Actor History

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

The `<AGENT_ID>` format depends on the actor's language — refer to the language-specific invocation skills for the exact syntax.

To check actor metadata and status, load the `golem-get-agent-metadata` skill. To revert actor state, load the `golem-undo-agent-state` skill.

## `actor oplog` — Query the Operation Log

Stream or search an actor's operation log (oplog). The oplog records every operation the actor has performed — invocations, side effects, persistence boundaries, etc.

```shell
golem actor oplog <AGENT_ID> [OPTIONS]
```

### Flags

| Flag | Description |
|------|-------------|
| `--from <INDEX>` | Start from a specific oplog entry index. Cannot be combined with `--query` or `--cursor`. The server refuses an index before the retained start of the oplog with `OPLOG_EXPIRED`, which names the index where the oplog starts. |
| `--query <LUCENE_QUERY>` | Search oplog entries using a Lucene query string. Cannot be combined with `--from`. |
| `--omit-payloads` | Show the entries that oplog pages omit only by their type, timestamp and size. Oplog pages omit an entry whose encoded form is larger than a server limit (1 MiB by default), for example an entry with a large snapshot, invocation input or host call response. Without this flag the CLI reads each omitted entry in full. |
| `--serve` | Serve an interactive HTML viewer on a local port and open it in the default browser. The viewer loads the oplog page by page through the API, runs Lucene queries on the server and can follow a running actor, so it works for oplogs of any size. `--from` and `--query` set the initial position and query. Runs until interrupted. |
| `--port <PORT>` | Port of the served viewer. A free port is chosen when omitted. Requires `--serve`. |
| `--no-open` | Do not open the served viewer in a browser. Requires `--serve`. |
| `--html <FILE>` | Write the selected entries into a self-contained interactive HTML viewer at `FILE` instead of printing them. Every entry is embedded, so prefer `--serve` for large oplogs. Can be combined with `--from` or `--query`. In structured formats the entries are still emitted on stdout. |
| `--open` | Open the file written by `--html` in the default browser. |
| `--obfuscate` | Export an obfuscated report for a bug report: customer values become tokens. Tokens are equal only inside one export, because each CLI process draws a new random key. The report is for reading, not for replay. Actor IDs, the actor type name of the exported actor and fingerprints are shown in clear. |
| `--keep-scalars` | Requires `--obfuscate`. Show numbers, bools, datetimes, durations and the mantissa, scale and unit of quantities in clear; never byte lists, discriminants, lengths or text. Leaks amounts, counters, numeric IDs, dates in values, resource IDs, consumed fuel, and every bool and small number that a token hides. |
| `--keep-shape` | Requires `--obfuscate`. Show discriminants, presence, and list, map and byte lengths; the values stay tokens. Leaks whether an optional value was present, which case occurred, item counts and payload sizes; map entries are sorted by value, so their order can show which token stands for which value. |
| `--keep-error-text` | Requires `--obfuscate`. Keep the free text of error messages. Leaks any customer value that the text contains, such as a URL, an input value or a file name. |
| `--max-entry-bytes <N>` | Requires `--obfuscate`. Read an entry that the oplog page omitted only when its size is at most `N` bytes (default 16777216). A larger entry stays omitted with its size. |
| `--page` | Read one page of at most 50 entries (the HTTP batch size) and print it as one `agent.oplog-page` document, with a `cursor` when the oplog has entries after the page. A search page can end early at the server's scan budget, so it can have fewer entries, or none, and still have a cursor. Cannot be combined with `--html`, `--serve` or `--obfuscate`. |
| `--cursor <CURSOR>` | With `--page`: read the page after the one that returned `CURSOR`. Pass the cursor back unchanged, with the same `--query`. The server refuses a cursor of another query or of another incarnation of the actor, or one past the end of the oplog, with `STALE_CURSOR`. A cursor below the retained start of the oplog gives `OPLOG_EXPIRED`. |

If neither `--from` nor `--query` is provided, the entire retained oplog is streamed, from its retained start. Without `--page`, the CLI follows the cursors to the end of the oplog.

### Obfuscated export

`--obfuscate` turns the output into a report for a bug report: customer values become tokens, and Golem metadata stays in clear. Without it, the output is the raw oplog and is not safe to share. The report is not anonymous, so tell the user its limits before they share it. See [Sharing an oplog](https://learn.golem.cloud/next/debug/oplog-export) for the details:

- A token is a pseudonym: equal values give equal tokens, so a reader who knows one value learns every place where it occurs.
- Some data is always kept: env and config entry names, names from customer code such as actor type, method, type and field names, entry timestamps and sizes, actor IDs and fingerprints.
- The actor ID of a keyed actor is a hash of the environment ID, the type ID and the key, with no secret. A reader who knows the environment ID can test a guessed key, so a key with few possible values, such as a user number or an email address, can be found.
- The `--keep-*` flags keep more data, and `--keep-error-text` can leak any customer value that an error message quotes.

Rules:

- The structured output is a sequence of documents: one `agent.oplog-export-header`, one `agent.oplog-export-entry` per entry and one `agent.oplog-export-coverage`, not the `agent.oplog` documents. Branch on `$type`.
- A sequence without a coverage document is from a failed export, and the exit code is not zero.
- Check `incomplete`, `hydrationFailures` and `startUnknown` in the coverage document before you use the report. `incomplete` is `true` when one of the two lists is not empty. `hostTypeMismatches` lists host payloads whose type differs from the type that the CLI expects, for example after a server upgrade; they are tokens in full, so use a CLI of the server's version.
- An omitted `Create` entry above `--max-entry-bytes` fails the export. Export again with a larger limit.
- Actor references are in clear in an `agent` node `{ agentId, agentType? }`, shown as `Type[<uuid>]` or as the UUID alone. Only the own references of the exported actor (the header `root` and its own `Create.agentId`) carry the actor type, from its `Create` entry. Every other reference holds the actor ID only. A UUID without the layout of a Golem actor ID stays a `str` token.
- The report holds only the named actor.
- Tokens are equal only inside one export or one `--serve` session. Do not compare two reports by their tokens.
- The `--keep-*` flags and `--max-entry-bytes` need `--obfuscate`. `--omit-payloads` and `--page` cannot be used with it, so there is no paged obfuscated export. `--serve --obfuscate` works; a served page that answers HTTP 409 means that the actor was created again, so start the viewer again; HTTP 404 means that the actor was deleted or that you may no longer read it.
- The user who exports reads the raw oplog with the `oplog : read` permission. Obfuscation protects the shared report, not the read.

### Output

Each text entry is printed with its index (e.g. `#00042:`) followed by a labeled header and fields. In structured formats (`json`, `yaml`, `toon`), `actor oplog` emits one output document per entry with `$type: "agent.oplog"`, `index`, `attribution`, and `entry`; parse stdout as a sequence of documents, not as one array or object. With `--page`, it emits one `agent.oplog-page` document: `entries` holds the page's `agent.oplog` documents, and `cursor`, when present, continues the read. The entry types rendered are:

| Entry | Description |
|-------|-------------|
| `CREATE` | Actor creation — shows timestamp, component revision, env vars, parent, initial plugins |
| `START` / `END` / `CANCELLED` | Durable host call — `START` shows the function name, input, and parent start index; `END` shows the result and the start index it completes; `CANCELLED` marks a call that will not complete. Span start, finish, and attributes are shown on these entries |
| `COMPLETION DELIVERED` / `COMPLETION DISCARDED` | Whether a completed host call's result was consumed by the actor |
| `INVOKE` | Actor method invocation started — shows method name, idempotency key, and input |
| `INVOKE COMPLETED` | Invocation finished — shows consumed fuel, whether its background work still drains until a later `INVOKE SETTLED` (`awaits settlement`), and result |
| `ENQUEUED INVOCATION` | Pending method invocation — shows method name and idempotency key |
| `ENQUEUED AGENT INITIALIZATION` | Pending actor initialization |
| `ENQUEUED SAVE SNAPSHOT` / `ENQUEUED LOAD SNAPSHOT` | Pending snapshot operations |
| `ENQUEUED MANUAL UPDATE` | Pending manual update — shows target revision |
| `SUSPEND` | Actor suspended |
| `ERROR` | Error with retry info — shows retry-from index and error details |
| `LOG` | Log entry — shows level and message |
| `GROW MEMORY` | Memory growth — shows size increase |
| `CREATE RESOURCE` / `DROP RESOURCE` | Resource lifecycle — shows resource id |
| `ENQUEUED UPDATE` / `SUCCESSFUL UPDATE` / `FAILED UPDATE` | Component update lifecycle |
| `ACTIVATE PLUGIN` / `DEACTIVATE PLUGIN` | Plugin lifecycle — shows plugin name, version, priority, and who requested it |
| `REVERT` | Oplog revert — shows the dropped region and who requested it |
| `SIMULATED CRASH` | Accepted simulated crash — shows who requested it; the restart follows |
| `RESUME REQUESTED` | Accepted resume that continues no interrupted invocation (of a suspended, idle or retrying actor, or a forced resume) — shows who requested it; changes no status |
| `CANCEL INVOCATION` | Cancelled pending invocation — shows idempotency key, and who requested the cancel (a management request, or the delete of an HTTP route's Durable Streams session); none for internal cleanup |
| `BEGIN REMOTE TRANSACTION` / `COMMITTED REMOTE TRANSACTION` / `ROLLED BACK REMOTE TRANSACTION` | Remote transaction lifecycle |
| `SNAPSHOT` | Snapshot data — shows mime type and data (JSON or binary size), and the filesystem snapshot name when the record has one |
| `SNAPSHOT CONFIRMED` | The named filesystem snapshot is in the store — shows the filesystem snapshot name |
| `OPLOG PROCESSOR CHECKPOINT` | Plugin oplog processor checkpoint — shows plugin, target actor, confirmed/sending indices |
| `SET RETRY POLICY` / `REMOVE RETRY POLICY` | Retry policy changes |
| `RESTART` | Actor restart |
| `RESUMED` | A start that continues an interrupted invocation; shows who requested the resume, none for a start that no resume asked for |
| `INTERRUPTED` / `EXITED` | Actor interrupted by Golem, or exited |
| `CARD INSTALLED` / `CARD DERIVED` / `CARD REVOKED` / `CARD EXPIRED` / `CARD TRANSFER STARTED` / … | Permission card lifecycle |
| `STREAM REGISTERED` / `STREAM ITEMS` / `STREAM END` / `STREAM CANCEL` / `STREAM SESSION` | Streaming invocation events |
| `ENQUEUED EXTERNAL TOOL` / `INVOKE EXTERNAL TOOL` | External function invocations on the actor |
| `OMITTED ENTRY` | Only with `--omit-payloads`, or when the CLI could not read the full entry: an entry too large for an oplog page — shows its entry type, timestamp and size in bytes. In structured formats its `entry` has `type: "Omitted"` |

### Examples

Stream the full oplog:
```shell
golem actor oplog <AGENT_ID>
```

Dump starting from entry 100:
```shell
golem actor oplog <AGENT_ID> --from 100
```

Search for specific entries:
```shell
golem actor oplog <AGENT_ID> --query "error"
```

Find every control and update request, with who requested it (`requester.original:<subject>` narrows it to one actor). A control is found on the entry of its effect:
```shell
golem actor oplog <AGENT_ID> --query "requester:/.+/"
```

Find entries by their metadata only: `entry-type` matches the type of the entry and `function-name` the host function of a `Start` entry, so a payload value with the same text does not match (write a `/` in a regular expression as `\/`):
```shell
golem actor oplog <AGENT_ID> --query 'entry-type:/^(Resumed|ResumeRequested)$/ AND requester:/.+/'
golem actor oplog <AGENT_ID> --query 'function-name:/^http::client::send$/'
```

Read a search page by page, passing back the `cursor` of each page until a page has none:
```shell
golem --format json actor oplog <AGENT_ID> --query "error" --page
golem --format json actor oplog <AGENT_ID> --query "error" --page --cursor '<cursor-of-previous-page>'
```

Explore the oplog in an interactive viewer (grouped by invocation, with foldable host calls, filters, server-side queries, decoded payloads and a follow mode) served locally and opened in the browser:
```shell
golem actor oplog <AGENT_ID> --serve
```

Write the viewer into a self-contained HTML file with the entries embedded, and open it:
```shell
golem actor oplog <AGENT_ID> --html oplog.html --open
```

Export an obfuscated report for a bug report into an HTML file:
```shell
golem actor oplog <AGENT_ID> --obfuscate --html report.html
```

Serve the viewer with each page obfuscated:
```shell
golem actor oplog <AGENT_ID> --obfuscate --serve
```

## `actor timeline` and `invocation timeline` — What Happened, in Order

Read what happened in an actor, or in one of its invocations, in oplog order: invocation steps (scheduled or pending, started, returned, finished, failed, settled, cancelled) with their operation and caller, waits, outgoing calls (actor calls, function calls and HTTP requests), function calls that the host rejected, controls with the principal that asked for them (`actor`), and errors. A control is the entry of its effect: a resume (`Resumed` when it continues an interrupted invocation, `ResumeRequested` otherwise), a simulated crash, the cancel of a pending invocation, an update, a revert, or the activation or deactivation of a processor. Interrupts are Golem's own and are not on the timeline, nor are the executor's own resumes, and its own cancel of a pending invocation is the `cancelled` step of that invocation. A wait or a call that the host denied before it ran has its `denial`. Each entry has its oplog index, its timestamp and its invocation ID (`<agent ID>.<UUID>`), or none for an entry of the actor itself. Invocations can overlap; each call belongs to the invocation that made it, also when other invocations started after it.

```shell
golem actor timeline <AGENT_ID> [--cursor <CURSOR>]
golem invocation timeline <INVOCATION_ID> [--cursor <CURSOR>]
```

Each call reads one page of the oplog and prints its timeline entries. Pass the `cursor` of the output back with `--cursor` to read the next page, until the output has no cursor. A page can have no entries and still have a cursor. To find the invocation of a call whose invocation started on an earlier page, the page reads that start by its index, and all these reads of one page share one scan budget of the server. When the budget ends first, the page is `incomplete`: it ends before the first entry whose invocation it did not find, and its cursor continues from that entry, so keep passing the cursor back. The cursor names the incarnation of the actor that the earlier pages read: when the actor was deleted and created again since, the next page fails as not found, so start again without `--cursor`. In structured formats the output is one `agent.timeline` or `invocation.timeline` document with `entries`, an optional `cursor` and `incomplete: true` on an incomplete page; branch on each entry's `kind` (`invocation`, `wait`, `call`, `rejectedCall`, `control` or `error`).

```shell
golem --format json actor timeline <AGENT_ID>
golem --format json actor timeline <AGENT_ID> --cursor '<cursor-of-previous-page>'
```

## `actor diff` and `invocation diff` — Where Two Runs Part

Compare two actors, or two invocations, to find where they part, for example two runs of one method, or an actor and its fork after both ran on. The diff aligns the two oplogs item by item from the start; for invocations, it takes only the items of each invocation, as `invocation timeline` attributes them. `--align` chooses what an item is, and the output names it in `alignment`; `common` and `position` count those items.

- `--align call` (the default) answers which operation first had another request or result. An item is a host call, from its `Start` with the request to the `End` or `Cancelled` with the result, or one other oplog entry, such as an invocation step. The worker records the delivery of a completion and the ends of concurrent calls in an order that the code does not decide, so two runs that did the same can have their entries in another order; this alignment does not report that. Items are in the order of their first entry. **It does not show that the code saw the same execution**: two runs whose call results were delivered in another order have no pair, but replay keeps the delivery order, and code that waits for the first result can take another branch.
- `--align entry` answers where the recorded histories first differ. Every oplog entry is an item, in oplog order, also an `End` or `Cancelled` with the result of its call, the delivery of a completion, and a frame of a request body with its payload. Such an entry names its call by `startOffset`, the distance in items back to the call's `Start`, so the deliveries of two calls in another order differ. In `invocation diff` the distance counts only the items of the invocation, so the entries of other invocations and of the actor between the `Start` and the entry do not count. In `actor diff` every entry is an item, so the distance is the one in oplog indexes. In `invocation diff`, the diff keeps the positions of at most 64 calls of each operand whose entries can still come (a call leaves at the delivery or discard of its completion). An entry of a call past them shows `"callCompared": false` and no `startOffset`: its call differs from no other call, and when it lies in the common part the page lists it in `notCompared`. It also reports orders that differ only in recording, such as an `End` before or after the delivery of another call's completion, so two runs that did the same can part.
 It reports the length of the common part (`common`), then the items from the first position at which they differ, as pairs. Each item of a pair has its `oplogIndex` (the `Start` of a call), the `endIndex` of a call that ended, its `kind` (aligned by call, for a call, `End`, `Cancelled`, or `Start` while it is open), and its host function (`function`), `request` and `result` where it has them. Aligned by call, the item of an HTTP `send` also has `requestBody`: the body from the frames under the call before its `End`, with its `length`, the `sha256` of its bytes and a `trailersSha256` over its trailers and terminal frame. The diff compares every byte of the body, but shows only these; two bodies of the same length with other bytes differ, and the order in which the worker recorded the frames does not count. The diff compares a body only when the result of the send says that its recording was complete at its `End`, and the frames before the `End` hold its terminal frame and every byte. A body whose recording finished after the `End`, and the body of a send that failed, show `"compared": false`: it differs from no other body, and the diff still compares the rest of the send. When such a send lies in the common part, the page lists its position and the oplog index of each operand's item in `notCompared`, and the text output prints a `Not compared:` line, so a common part does not hide what the diff did not compare. In the table of pairs, the text output also names a request body or a call that the diff did not compare, next to the parts that differ. Open the entries with `actor oplog --from <INDEX>`. Two items are the same when these are the same; oplog indexes, timestamps and IDs do not count, and, aligned by call, neither do the completion hints of a call, nor how the worker cut its request body into frames, nor the `recording_complete_at_end` flag in the result of an HTTP `send`, which the worker sets by timing. The diff shows and compares the entries of each map in a `request` or `result` in the order of their keys, because the worker records them in the order of a hash map; the values of one key keep their order. A pair has `null` on the side that has no item at the position.

```shell
golem actor diff <AGENT_A> <AGENT_B> [--align call|entry] [--cursor <CURSOR>]
golem invocation diff <INVOCATION_A> <INVOCATION_B> [--align call|entry] [--cursor <CURSOR>]
```

Each call reads one page of the oplog of each operand, and, aligned by call, at most one more page of each to find the end of an open call, and up to 32 single entries of each again for the request body of an open HTTP `send`: its data frames that wait for the bytes before them, and those that hold its bytes after its last full SHA-256 block. Before it reads such a frame again, a page reads it once by its index when it has no cursor there, to find its component revision. The first call also reads the `Create` entry of each actor. Until `invocation diff` finds the first entry of an invocation, a call also searches the oplog of its actor for the invocation ID: at most twice on the first page, and once on a later page. `invocation diff` also reads, one entry at a time, each owner of a call that is not on its oplog page, up to the start of the invocation, and the start of an invocation that the search finds at the end of the oplog; these reads grow with the depth of the chain, not with the page size. A page of either diff reads the start of an item by its index when it has no cursor there. The server scans the oplog for the component revision of each entry that a page reads by its index, and all these scans of one operand on one page share one scan budget of the server, also when both operands are of the same actor. When the budget ends first, the page is `incomplete`: it ends before the start of the operand, or before the first item whose owner it did not find, so it can have no pairs. Its cursor keeps where the scan of each actor goes on and what the page found about the owners of the items that the next page reads again, so keep passing the cursor back. While a call stays open, the page stops at it and the next page goes on looking for its end. A cursor keeps where each operand goes on, so the next page can have another page size, and an operand whose oplog ended stays ended when its actor runs on. While a `send` stays open, the cursor also keeps the progress of its request body, so it is longer; it holds no byte of the body, only the state of its SHA-256 and where its frames lie, and the next page reads those frames again. A body whose bytes after its last full SHA-256 block come from more than 16 frames is not compared. Pass the `cursor` of the output back with `--cursor`, with the same operands and the same `--align`, to read the next page; a cursor of the other alignment, or of other invocations, is refused before any read. A cursor holds the incarnation of each actor that the first page read, so after either actor was deleted and created again it fails as not found (`AGENT_NOT_FOUND`); start again without `--cursor`. The text output prints the next page's `--align` and `--cursor`. Read pages until the output has no cursor. A page can have no pairs and still have a cursor while the common part goes on, a call stays open, or the page is `incomplete`; the first page with pairs shows where the operands part. The diff needs `oplog : read` on both operands; without it on one of them, it shows nothing. In structured formats the output is one `agent.diff` or `invocation.diff` document with `alignment`, `common`, `pairs`, an optional `notCompared`, an optional `cursor` and `incomplete: true` on an incomplete page.

```shell
golem --format json invocation diff <INVOCATION_A> <INVOCATION_B> --align entry
golem --format json invocation diff <INVOCATION_A> <INVOCATION_B> --align entry --cursor '<cursor-of-previous-page>'
```
