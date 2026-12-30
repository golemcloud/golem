---
name: golem-invoke-agent-rust
description: "Invoking a Rust Golem actor (agent) method from the CLI. Use when asked to call, invoke, or run a method on a deployed actor using golem actor invoke."
---

# Invoking a Golem Actor with `golem actor invoke`

Both `golem` and `golem-cli` can be used — all commands below work with either binary.

## Usage

```shell
golem actor invoke <AGENT_ID> <FUNCTION_NAME> [ARGUMENTS...]
```

This invokes a method on a deployed actor and **waits for the result**. Addressed by its key, the actor is automatically created on first invocation if it does not exist yet. Standard output, error, and log streams from the actor are streamed live to the terminal by default.

## Encoding Parameters

Pass one shell argument per user-supplied method parameter, in signature order. Exclude `self` and config parameters. Do not pass a JSON object wrapping all parameters. A struct-valued parameter is one argument.

Skip an `InvocationContext` parameter (the SDK supplies it) and keep the order of the user-supplied inputs. Awaited, triggered, and scheduled invocations share the same CLI argument parser.

| Method signature | CLI method and arguments |
|------------------|--------------------------|
| `fn prompt(&self, text: String)` | `prompt '"hello"'` |
| `fn submit(&self, request: Request)` with `struct Request { text: String }` | `submit 'Request { text: "hello" }'` |
| `fn process_order(&self, order_id: String, quantity: u32)` | `process_order '"order-456"' 42` |
| `fn history(&self)` | `history` |

For a method with no user-supplied parameters, omit arguments; `history '{}'` supplies an extra argument. Quote each native literal as one shell argument. For a string parameter, if native literal parsing fails, the CLI uses the argument as raw text. Passing `'{"text": "hello"}'` to `prompt` therefore passes that entire JSON text as the string; it does not extract `text`.

Custom HTTP endpoints use a different rule: structured JSON bodies contain named body parameters, even for one parameter. The `submit` signature above needs `{"request": {"text": "hello"}}` over HTTP when `request` is a body parameter. Path/query/header parameters are not body fields; unstructured text and binary parameters use raw bodies. Load `golem-http-params-rust` for HTTP mapping.

`--format json` selects output formatting, not input encoding. Triggered and scheduled CLI invocations use the same positional arguments.

## Output

Text output renders return values using Rust syntax. Multiple return values are rendered as a Rust tuple, for example `(1, "ok")`. Methods returning `()` or no value print `void` in text mode.

For machine-readable output, use `--format json`, `--format yaml`, or `--format toon`. Streaming methods emit invocation lifecycle documents in order: `accepted`, `result`, any stream `item`/terminal events, and `finished`. Scalar fields accompanying streams are in the `result` event's `value`.

## Streaming Parameters and Results

Use `-` as the argument for exactly one direct stream parameter to bind it to stdin. By default, `--stdin-format value` reads one Rust value per line, strips only the line terminator, preserves blank lines as values, and does not accept multiline values. `--stdin-format raw` is available only for a direct `stream<binary>` or `stream<u8>` parameter. For `stream<binary>`, each logical item is a fixed 64 KiB chunk except the final shorter chunk. For `stream<u8>`, each byte is one logical item.

```shell
printf 'Some(1)\nNone\n' | golem actor invoke 'MyAgent()' consume_values -
cat input.bin | golem actor invoke 'MyAgent()' consume_bytes - --stdin-format raw
```

`--stdout-format value` is the default and renders stream items as Rust values. `--stdout-format raw` writes only bytes and requires exactly one direct `stream<binary>` or `stream<u8>` result.

```shell
golem actor invoke 'MyAgent()' produce_values --stdout-format value
golem actor invoke 'MyAgent()' produce_bytes --stdout-format raw > output.bin
```

In structured CLI formats, invocation output is a sequence of lifecycle documents rather than one object or array. Streaming invocation is durable: disconnecting or pressing Ctrl-C detaches the current transport without cancelling the invocation. The CLI does not retry automatically. Use `--save-session <PATH>` on the initial invocation, then `--resume-session <PATH>` after a detach or `--takeover-session <PATH>` to fence an attached transport explicitly.

## Actor Address Format

An actor is addressed either by its **key** — the actor type and its constructor parameters — or by its **actor ID**, a UUID that Golem issues:

```
AgentTypeName(param1, param2, ...)
AgentTypeName[<AGENT_ID>]
<AGENT_ID>
```

`AgentTypeName(params)` reaches the keyed actor of the parameters and creates it when it is missing. An actor created without a key (for example with `golem actor create` without `--keyed`) is reachable only by its actor ID; an ID address never creates an actor.

The address can optionally be prefixed with environment or application paths:

| Format | Description |
|--------|-------------|
| `AgentTypeName(params)` | Actor type and constructor parameters |
| `env/AgentTypeName(params)` | Environment-specific |
| `app/env/AgentTypeName(params)` | Application and environment-specific |
| `account/app/env/AgentTypeName(params)` | Account, application, and environment-specific |

For actors with no constructor parameters, use empty parentheses: `AgentTypeName()`.

## Examples

### Invoke a method with no parameters

```shell
golem actor invoke 'MyAgent()' get_status
```

### Invoke a method with parameters

```shell
golem actor invoke 'MyAgent("user-123")' process_order '"order-456"' 42
```

### Invoke with an actor that has constructor parameters

```shell
golem actor invoke 'ChatRoom("general")' send_message '"Hello, world!"'
```

### Invoke in a specific environment

```shell
golem actor invoke 'staging/MyAgent("user-123")' get_status
```

## Available Options

| Option | Description |
|--------|-------------|
| `-t, --trigger` | Only trigger the invocation without waiting for the result (fire-and-forget) |
| `-i, --idempotency-key <KEY>` | Set a specific idempotency key; use `"-"` for auto-generated |
| `--no-stream` | Disable live streaming of actor stdout/stderr/log |
| `--stdin-format value\|raw` | Select stdin stream framing; defaults to `value` |
| `--stdout-format value\|raw` | Select stream result rendering; defaults to `value` |
| `--schedule-at <DATETIME>` | Schedule the invocation at a specific time (requires `--trigger`; ISO 8601 format) |
| `--expected-fingerprint <UUID>` | Fail, and run nothing, unless the actor is the incarnation with this fingerprint |

## Idempotency

Every invocation uses an idempotency key. If not provided, one is generated automatically. The same idempotency key guarantees that the invocation is executed at most once, even if the CLI call is retried.

```shell
golem actor invoke -i my-unique-key 'MyAgent()' do_work
```

## Auto-Deploy

If the actor's component has not been deployed yet and the CLI is run from an application directory, `golem actor invoke` will automatically build and deploy the component before invoking.

## Value Syntax

The constructor parameters in the key and the method arguments use **Rust syntax**:

- Field names use `snake_case`
- Options: `Some(value)` / `None`
- Records: `MyRecord { field_one: 1, field_two: "hello" }`
- Enums/Variants: `MyEnum::VariantName` or `MyEnum::VariantName(value)`
- Tuples: `(1, "hello")`
- Results: `Ok(value)` / `Err(value)`

For `fn update_profile(&mut self, profile: MyProfile)` with `struct MyProfile { display_name: String, age: Option<u32> }`, pass one struct value, not a wrapper containing `profile`:

```shell
golem actor invoke 'MyAgent("user-123")' update_profile 'MyProfile { display_name: "Alice", age: Some(30) }'
```
