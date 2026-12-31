---
name: golem-define-tool-rust
description: "Defines and implements a typed Golem function (tool) in Rust. Use when creating a function provider, command schema, or callable function component."
---

# Define a Golem function in Rust

Declare the public command surface with `#[tool_definition]`, then implement it with
`#[tool_implementation]`. The macro generates metadata, guest exports, and a typed client.

```rust
use golem_rust::{tool_definition, tool_implementation};

#[tool_definition(version = "1.0.0")]
pub trait Echo {
    async fn echo(&self, value: String) -> String;
}

struct EchoImpl;

#[tool_implementation]
impl Echo for EchoImpl {
    async fn echo(&self, value: String) -> String {
        value
    }
}
```

Use `IntoSchema` and `FromSchema` for custom inputs, outputs, and error payload types. For a
declared command error in `Result<T, E>`, derive `golem_rust::ToolError` on `E` and annotate its
variants with `#[tool_error(...)]`. Keep the definition and implementation in provider source;
never edit macro-generated bindings. A function component can provide functions without defining an actor.

## Reuse the results of a read-only command

Declare a time-to-live (TTL) on a read-only command to let Golem reuse its result:

```rust
#[command(annotations(read_only = true, ttl = "30s"))]
async fn exchange_rate(&self, currency: String) -> String;
```

A later call on the same actor gets the stored result, and the command does not run again, when the
input, the caller, the caller's permissions and the call's environment variables are the same. A
change to the actor's files or permission cards drops the result, and so does a restart of the actor.
The result is also dropped when a method of the actor finishes, or a direct call of a function on the
actor, unless it is read-only. A result that a method got is thus not reused after that method finishes.
Work that a method leaves waiting can continue during a later method. Golem drops the results again
before the first method or direct function call that starts after that work ends. Until then, a call
can get a result from before a change that this work made.

- Golem trusts the declaration. Use a TTL only if a result of that age is correct, also when it comes
  from the network or another actor. When a method changes an external service and then calls the
  function again before it finishes, it can get the result from before the change.
- The TTL of a command also covers the results of other functions that it calls. A shorter TTL of an
  inner command does not shorten it, so declare a TTL that is correct for the oldest data in the result.
- Golem reuses only successful results. It does not reuse calls with stdin, stdout or stderr, inputs or
  results that contain streams, secrets, quota tokens or permission cards, or calls with a scope card.
- Middleware that wraps the function still runs on each call, unless it declares that a reused result
  may skip it.
- A new value of a secret, or its deletion, does not drop a stored result. Do not declare a TTL on a
  command that reads a secret if a rotation or deletion must take effect at once.
- Without a TTL, each call runs. A TTL on a command that is not read-only is a declaration error.

## Prompt hints and environment defaults

Put `#[prompt("Use this command to report status.")]` on the function trait method. The hint belongs only to that command body; it does not inherit from a parent or apply to siblings. Bodyless subtree methods cannot carry a hint. Omission differs from `#[prompt("")]`. This is discovery metadata, not MCP prompt serving.

Declare option fallback with `#[arg(cwd = "option", env = "PWD", default = "/")]` on the method, and global flag fallback with `#[arg(verbose = "global", kind = "flag", env = "VERBOSE")]`. These annotations declare environment fallback metadata. For command-line parsing with a supplied call environment, an explicit argument wins over the named variable, which wins over the declared default. The metadata does not read host environment variables or make Bash forward exported variables; Bash integration is not yet implemented. Typed clients and MCP do not supply a shell environment.

## Temporary files

Each call has an empty directory `/tmp/<name>/` of its own, where `<name>` is the declared name of the function. `TMPDIR` and `TOOL_TMP` name it. The call can write there without `filesystemAccess: allowed` and without a filesystem permission. Golem deletes the directory when the call ends, so write a result that must last to another path of the actor's filesystem, which needs that access.

A rename or a hard link between `/tmp/<name>/` and any other directory fails with a cross-device error; copy the file instead. `/etc/<name>/` (`TOOL_CONFIG`) and `/mnt/<name>/` are read-only for the call, and hide the actor's files at these paths.

## Declare HTTP routes

```rust
#[tool_definition(mount = "/reports")]
pub trait Report {
    #[endpoint(get = "/status/{id}")]
    fn status(&self, id: String) -> String;
}
```

This declares `GET /reports/status/{id}`. Use `#[endpoint(prefix = "/admin")]` on a subtree method to supply a prefix without emitting a route. Every nonroot ancestor needs an endpoint or prefix; command names and aliases never supply path segments. A body-bearing parent endpoint supplies its suffix to children too. Grafting keeps the parent mount, discards the child's standalone mount, and retains the child-root HTTP declaration unless the graft site overrides it.

Endpoint arguments include `route_id = "status"`, `headers("X-Token" = "token")`, `response_headers("X-Result" = "ready")`, `mode = "plain"`, and `durable_streams(...)`. Query templates such as `/status/{id}?format={format}` bind declared inputs. Durable Streams options accept `input("stdin", name = "upload", content_type = "text/plain")`, `output("stdout", name = "download")`, `max_concurrent_readers_per_stream`, and `max_append_requests_per_second_per_stream`.

Path bindings require scalar inputs; query/header sources reject body-only complex values. GET, HEAD and DELETE implicitly bind remaining eligible inputs from query parameters. Mount and prefix captures must name globals in scope at that node. Plain stdin routes cannot leave required inputs in the JSON body. Functions reject actor auth/CORS/system variables and platform-managed response headers.

Omitted mode means `durableStreams` when the command is non-idempotent and declares any standard stream, otherwise `plain`. Only the command's own annotation controls idempotence; explicit mode wins. Default route IDs use the dot-separated canonical command path. HTTP declarations do not change CLI/MCP invocation compatibility or implement serving.
