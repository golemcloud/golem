# golem-rust

A library that help writing [Golem](https://golem.cloud) programs by providing higher level Rust
wrappers for Golem's runtime APIs, including functions for defining and performing operations
transactionally.

## Static agent config

Enable `export_golem_agentic`, derive `ConfigSchema`, and inject `Config<T>` with
`#[agent_config]` on the agent constructor parameter:

```rust
use golem_rust::{ConfigSchema, FromSchema, FromWire, IntoSchema, IntoWire, WireSchema};
use golem_rust::agentic::{Config, ConfigValueError};

#[derive(IntoSchema, FromSchema, IntoWire, FromWire, WireSchema)]
struct Settings {
    label: String,
    count: u32,
}

#[derive(ConfigSchema)]
#[config_schema(rename_all = "camelCase")]
struct AppConfig {
    #[config_schema(default = r#"{"label":"code-default","count":31}"#)]
    settings: Settings,
    #[config_schema(rename = "maxChars", default = "19")]
    max_chars: u32,
    #[config_schema(default = "null")]
    optional_label: Option<String>,
}

fn read(config: &Config<AppConfig>) -> Result<u32, ConfigValueError> {
    Ok(config.get()?.max_chars)
}
```

An oplog processor can use the same `ConfigSchema` derive with `export_oplog_processor`
instead of `export_golem_agentic`. Return `oplog_processor::installation_config_schema::<T>()`
from `describe_installation_config` and read the installation's values with
`Config::<T>::new().get()`. Installation config accepts static fields, not secret fields.

Each `Config::get()` calls the whole config loader and reads the host's captured
values. It returns a `Result` and adds no SDK value cache. It does not evaluate a factory
or supply an SDK-local default. Config-backed `Secret::get()` still fetches and
reveals a fresh secret. A `default` attribute is a string containing
canonical schema JSON data. Metadata discovery validates it against the field's
schema and exports it in both native and wire declarations. An invalid default
fails discovery explicitly. Serde enum tagging is not the canonical schema codec;
for a prefix-discriminated union, use a JSON string such as `"selected:value"`.
Defaults cannot contain capabilities, streams or futures, or supply managed
bindings. Do not put a default on a `secret` or `nested` field.

Code defaults complete absent static values below deployment and creation fills.
They do not repair an invalid supplied value or a broken catalog selector. An
omitted optional default differs from `default = "null"`. A supplied null clears
an optional default; false, zero, empty strings and empty lists are supplied
values, not absence. Optional tuple elements retain their positions.

Field names default to lowerCamelCase at metadata production; `rename` or
`rename_all` can supply an explicit mapping. For example, `request_timeout`
becomes `requestTimeout` in manifest keys, CLI paths and Secret paths; the Rust
field remains `request_timeout`.
`rename_all` accepts `preserve`, `camelCase`, `PascalCase`, `snake_case`,
`kebab-case` and `SCREAMING_SNAKE_CASE`; a field's `rename` wins. Names must be
nonempty, cannot contain dots, double quotes or backslashes or start with `$`,
and cannot collide after lowerCamelCase normalization, even when explicit
spellings differ. A slash is not a path separator. The same declared paths appear in metadata, host reads and creation
parameters. Catalog lookup uses its exact path; these attributes do not recase
catalog selectors.

Config data schemas project record fields and Enum/Variant case names to
lowerCamelCase after ordinary `#[schema(...)]` naming. They reject projected
name collisions throughout the graph, including in recursive definitions and
collection elements. Schema examples follow those names at roots and nested
nodes. Arbitrary string map keys and string data stay unchanged. Ordinary
method schemas and their examples keep their native names; Serde names are
independent of both schema representations. See the shared
[type mapping](https://learn.golem.cloud/next/type-mapping) for canonical sum
values, including explicitly declared unions.

The generated `AppConfigRpc` carries creation fills. Its fields retain Rust
identifiers and use `Option<T>`: `None` omits a fill, while `Some(None)` supplies
null for an optional field. `#[config_schema(nested)]` flattens another config
schema under the field's declared path. A group derives `ConfigSchema`; a whole
data record such as `Settings` uses the schema and wire derives shown above
(`Schema` is shorthand for these five derives), not only `ConfigSchema`.
Without `nested`, `settings` is one whole value, not separate declarations for
`settings.label` and `settings.count`. Give it a whole-record default or creation
fill, for example `--config 'settings={"label":"creation","count":0}'`.
Recursive types and discriminated unions use the same schema and wire derives.

The runnable [`agent-sdk-rust` config agents](../../../test-components/agent-sdk-rust/src/config.rs)
and the SDK's `config_conformance` tests use the independent
[`config-conformance` corpus](../../../test-data/config-conformance/README.md).

## Caller identity

A constructor or method reads who is calling from an `InvocationContext` parameter. The SDK supplies it;
it is not part of the input schema, and callers do not pass it.

```rust
use golem_rust::agentic::{InvocationContext, Principal};

fn who_am_i(&self, ctx: InvocationContext) -> String {
    match ctx.caller().original() {
        Principal::User(user) => user.subject().to_string(),
        other => other.kind().as_str().to_string(),
    }
}
```

`ctx.caller().original()` is the principal that started the call chain (for example the signed-in user), and `ctx.caller().immediate()` is the principal that made this call. A `Principal` or `Caller` is a live value: it cannot appear in a method, constructor or tool signature or inside a value type, and the build fails with a message that points to `ctx.caller()`. To keep an identity as data, store `ctx.caller().original().principal_ref()`, a `PrincipalRef`: an issuer and a subject that grant nothing by themselves. Compare it with `PrincipalRef::equals`. `PrincipalRef::parse` reads the text form `("<issuer>","<subject>")`.

## Saga transactions

`fallible_transaction` returns after one attempt and compensation. Use
`infallible_transaction` to retry a fully compensated failure with the host's
bounded saga retry policy. Both functions return `Result<Out, TransactionFailure<Err>>`.
Return operation failures as `Result`, and propagate them with `?` in the body.

Successful operations register compensations. A failed attempt runs them in
reverse order. A compensation failure returns `FailedAndRolledBackPartially`
immediately; the SDK does not repeat partly compensated side effects.
`RetryExhausted` retains the last operation error. `RetryPolicyError` retains
that error and the host's policy error, and never substitutes immediate retries.

The SDK resolves policies with verb `saga`, the agent URN as the noun,
`attempt` starting at 1 for the first failed attempt, and
`error-kind` set to `operation-error`. No transaction name is available in this API.
Reading the agent identity uses `get_self_metadata` and requires self-view
permission. An identity lookup failure returns `RetryPolicyError`.
No matching policy selects the configured default. The host rejects unbounded
policies and changed effective policies rather than resetting the retry budget.
It records decisions, jitter, and policy errors for replay. The SDK carries the
opaque continuation between compensated failures and uses the durable clock and
timer; elapsed time includes body execution, compensation, and waits.

## Outgoing HTTP

Use `golem_rust::http` for WASI HTTP p3 requests in async agent methods. No separate
HTTP client crate is needed. The SDK uses standard `http` request builders:

```rust,no_run
use golem_rust::http::{self, Request};

async fn fetch_text(url: &str) -> Result<String, Box<dyn std::error::Error>> {
    let request = Request::get(url).body(Vec::new())?;
    let response = http::send(request).await?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()).into());
    }
    Ok(http::response_text(response).await?)
}
```

`send` accepts a buffered `Request<Vec<u8>>` and checks upload and transmission
errors. It does not reject HTTP error statuses, follow redirects, or retry on its
own. Read status and headers before consuming the response with `response_bytes`,
`response_text`, or `response_json::<T>` (the default `json` feature). These helpers
buffer the entire remaining body and propagate final body errors. For large bodies,
read frames from `response.into_body()` using `http_body_util::BodyExt` instead.

For JSON requests, set `Content-Type: application/json` and use
`.body(serde_json::to_vec(&value)?)`. Low-level p3 bindings and HTTP adapters are
available through `golem_rust::wasip3::{http, http_compat}`. Sending requires the
Golem WASI p3 runtime, not a native socket executor.

## Self metadata and restrictive permissions

`get_self_metadata().await` returns `Result<AgentMetadata, AgentOperationError>`. Handle
`AgentOperationError::PermissionDenied` as a denied `get-self-metadata` operation:
view permission on the running agent (`agent(?agent) @ ?agent : view : *`) must be
admitted by the effective permission card and permitted by the `initialCard` upper
bound. `AgentOperationError::BackendError` retains the backend cause. The SDK does
not unwrap these errors or retry with broader permissions.

Pure initialization does not implicitly read self metadata. Keep metadata reads out
of an untrusted evaluator rather than granting self-view for bootstrap. Declare no
tools or secrets and admit only the host operations the evaluator needs.

Snapshot restoration reads `GOLEM_AGENT_ID` and `GOLEM_AGENT_TYPE` from the environment.
`agentic::get_agent_id()` reads `GOLEM_AGENT_ID` through WASI, and a generated client's
`bind_self` reads `GOLEM_AGENT_TYPE`. These paths need the corresponding environment-read
permissions, not self-view.

Self metadata includes stored environment and configuration fields without the
per-key permission filtering used by WASI environment/configuration reads. An empty
or denied WASI read does not establish that those fields are inaccessible through
metadata. Self-view is not an identity-only permission; keep it denied for untrusted
code that must not read those fields. Do not log full metadata to diagnose a denial.

## Optional schema validation

Simple guests do not include regex automata or URL/IDNA/ICU tables. Enable the
`regex` feature for regex-constrained text and regex union discriminators, and
`url` for URL value validation and `url::Url` conversions. `rich-validation`
enables both. The regex dialect and WHATWG URL/IDNA behavior are unchanged;
validation that needs a disabled feature returns an explicit error, including
when registering a tool with regex constraints or validating URL defaults.
Schema representation, fixed MIME/unit/identifier grammars, and non-regex union
discriminators remain available without these features. A tool client decodes
its tool descriptor, including regex restrictions, without validating it: the
Golem host validates registered tools and checks each call against them.

## Retrying user code with semantic policies

Named policies are selected by the Golem host. The selected policy can be compiled into a local
schedule and applied to arbitrary async user code:

```rust
let raw = resolve_retry_policy("send", "email://welcome", &context)
    .map_err(std::io::Error::other)?
    .expect("matching named policy");
let schedule = RetrySchedule::try_from(&raw)?;

schedule
    .retry_with_properties(
        async || send_email().await,
        |error| error.retry_properties(),
    )
    .await?;
```

To use a named policy definition without installing or resolving it through the host, compile its
inner policy directly:

```rust
let named = NamedPolicy::named("email", Policy::immediate().max_retries(3));
let raw = named.try_to_raw()?;
RetrySchedule::try_from(&raw.policy)?
    .retry(async || send_email().await)
    .await?;
```

`RetrySchedule` is a user-space guest loop. It does not install a policy or create executor
`RetryAttempt` entries, and its attempts are not one host-managed retry sequence. Host calls made
by the loop retain their normal durable replay and suspension behavior.

## Custom durable operations

`golem_rust::durability::Durability` is for library code that turns an otherwise raw operation
into a durable call. `new` encodes the request but does not begin execution or observe the call.
Synchronous runners begin when called; async runners begin and observe on their first poll.
Dropping an unpolled runner opens no custom invocation. Code between construction and execution
is outside that operation.

Async runners install their custom scope around polling and destruction, then restore the actual
caller's scope. Concurrent futures can run sibling operations, including borrowed and non-`Send`
bodies. Nested operations must finish or be dropped before the parent finishes. Await nested work
inside the body; detached `spawn_local` work does not automatically acquire the custom scope.
Body resources are destroyed before the response is recorded. Dropping an unfinished operation
leaves it incomplete, so recovery can re-execute its whole body; make repeated external effects
safe. A Rust panic on the default `wasm32-wasip2` target aborts rather than running drop cleanup.

## External Durable Streams

`golem_rust::durable_streams` (the default `json` feature) reads and appends to
external Durable Streams servers through `golem:agent/durable-streams@2.0.0` resources.
Each SDK reader or writer constructs one resource, journaling its immutable
URL, mode or producer identity, deadline, and pinned secret identity without HTTP.
All batches and retries reuse that resource; follow-up calls carry only read
checkpoints/options or append payload/sequence/close. Rust ownership releases
the resource when the client is dropped, including an unconsumed native stream.
Reader `close()` stops consumption; writer `close()` sends a close-only append.
Neither replaces the resource or releases it before the client is dropped.
The host handles HTTP, SSE framing, authentication and protocol errors. No
custom durable scope or SDK HTTP client is needed.

```rust,no_run
use golem_rust::durable_streams::{
    DurableStreamWriter, ExternalDurableStream, ReadOptions, WriteOptions,
};

async fn copy(source_url: String, target_url: String) -> Result<(), Box<dyn std::error::Error>> {
    let mut input = ExternalDurableStream::<Vec<u64>>::json(source_url, ReadOptions::default()).await;
    let mut output =
        DurableStreamWriter::new(target_url, "application/json", WriteOptions::default()).await?;
    while let Some(value) = input.next().await? {
        // Each array is one logical JSON message, not a flattened batch.
        output.append_json(&[value], false).await?;
    }
    output.close().await?;
    Ok(())
}
```

Use `ExternalDurableStream::bytes` for individual bytes (`u8`), and
`append_bytes` for byte payloads. Read batch boundaries do not preserve append
chunk boundaries. JSON decoding uses Serde directly on each complete raw JSON
value, retaining exact integers and nested arrays. Use `Box<serde_json::value::RawValue>`
to retain arbitrary JSON without numeric conversion.

Readers default to offset `-1`, catch up, then long-poll. `ReadOptions` selects
SSE or repeated catch-up, the per-attempt deadline, idle delay and consecutive
retry budget. Offset `now` is resolved once by catch-up; subsequent reads use
the returned opaque offset and cursor. A batch is drained before the next pull;
its final payload is delivered before EOF. Empty, up-to-date, or 204 responses
are not EOF, and 410 is a typed `Gone` error. The host caps batch size; retrying
an oversized batch with the same limit cannot make progress.

`next()` retains typed `Error` details. With `export_golem_agentic`,
`into_agent_stream()` creates an ordinary lazy `AgentStream<T>` for local reads,
output, nested fields and RPC arguments. Local native reads use the existing
`Result<Option<T>, String>` contract; a forwarded producer failure traps instead
of silently ending the stream. Use result-valued native streams when an
application error must be a recoverable item. Active streams cannot be
snapshotted; replay reconstructs buffered items and their consumption index.

`ReadOptions::auth` and `WriteOptions::auth` take `Arc<schema::wit::wire::Secret>`.
For an agent configuration `Secret<String>`, call `handle()` and transfer the
returned `GuestSecretHandle` with `take()` into the `Arc`; do not call `get()`
or a reveal operation. The host resolves the pinned secret revision only on the
live request and sends it as a Bearer token. URLs must use HTTPS (HTTP is allowed
only for localhost/loopback); redirects are not followed.

Writers generate one durable producer ID unless `WriteOptions::producer_id` is
supplied. The ID, epoch, sequence, encoded payload and close flag remain fixed
through retries. Cancelling or failing an append leaves it pending: call
`retry_pending()` to resolve the exact request before supplying different data.
Only acknowledgement advances the sequence. Close-only also consumes a sequence.
`AppendReceipt::next_offset` is an `Option<String>`: a successful acknowledgement
may omit the offset, and the SDK preserves `None`. Receipts do not expose a
duplicate flag because HTTP 204 can acknowledge either a duplicate append or a
fresh close-only request. Producer epoch and sequence determine acknowledgement,
independently of whether an offset is present.
Transient transport, timeout, 429 and unavailable errors use bounded retries
and durable timers, respecting Retry-After; protocol/conflict errors do not.
An active bounded HTTP request remains resident; idle/retry timers can suspend.

Exactly-once external effects rely on the peer atomically persisting and
retaining producer deduplication state.
Golem forks copy checkpoints, producer IDs, epochs and pending data: they do not
call a Durable Streams fork API or create independent producers. Divergent
branches can collide on the same tuple; a later acknowledged sequence is a typed
`ProducerDiverged` error, never automatic renumbering. Create a distinct producer
explicitly when independent writes are required, without abandoning uncertain data.

## Guest exports and binary size

Enable `export_golem_agentic` for every agent, tool, or middleware component.
All such components export the same agent, tool, middleware, and snapshot
interfaces. There is no role-selection or no-agent feature.

Implementation macros install capability-specific dispatch tables at component
startup. `#[agent_implementation]` retains the agent and snapshot runtime,
`#[tool_implementation]` retains tool dispatch, and `#[tool_middleware]` or
`#[universal_tool_middleware]` retains middleware dispatch. Definition-only
macros and unused generated clients do not install runtimes.

Absent capabilities discover as empty lists. Tool and middleware lookups and
invocations return `InvalidToolName`; agent initialization and invocation return
`InvalidInput`. Snapshot load returns an unsupported error. Agent definition
and snapshot save trap with an explicit unsupported message because their WIT
signatures have no error result.

## Tool resource reads

Use `#[resource]` on a `#[tool_definition]` command method to declare a resource
read projection:

```rust,ignore
#[resource(payload = "stdout", not_found = "report-missing")]
fn report(&self, stdout: OutputStream) -> Result<Report, ReportError>;

#[resource(payload = "result")]
fn structured_report(&self) -> Report;
```

`"result"` selects the existing structured result. Other payload names select an
output stream, such as `"stdout"`. The optional `not_found` value names a declared
error case. Definition validation checks that the selected result, stream and
error exist. Without the attribute, the command has no resource read projection.
`ToolCommand::resource_read()` exposes this declaration through reflection.

The attribute only adds metadata. It does not imply read-only behavior, enable
resource export, change caching, or change ordinary command calls. Resource
serving is not available yet. The current manifest does not accept `mcp.resources`.
A future deployment option will control resource export; GOL-1660 will add
serving for declared payload selections.

## Tool output and result ownership

After a tool handler returns success or a declared error, the generated dispatch
attempts to finish stdout and stderr independently. A finish failure does not
replace the structured outcome. An explicit `OutputStream::finish` or `fail`
consumes the shared writer, so implicit finishing cannot replace its terminal.
SDK result-encoding failures and host declaration-validation failures (including
undeclared named errors with decodable payloads) are `InvalidResult`; outputs
finish normally for these returned outcomes. Structurally undecodable wire
payloads can instead produce host runtime or protocol errors. An ordinary handler panic
remains a panic or trap, not `InvalidResult`. The SDK does not guarantee implicit
finishing during panic unwinding or after a trap.

`ToolInvocationOutput::close` permanently closes only that output. It does not
close its sibling or cancel the invocation. Later `next` calls return `None`.
Dropping a pending `next` future does not guarantee that a later read resumes it;
the SDK adds no pending-read or buffering mechanism.

`ToolInvocation::detach_result` permanently stops structured result delivery.
Pending and future `result` observers return
`ToolError::Rpc(RpcError::Protocol("tool result delivery is detached"))`, not
`RpcError::Cancelled`. This is a local observation error, not invocation
cancellation. Dropping one `result` future is not detachment: other observers
and outputs still share the cached outcome.
Detachment releases unclaimed cached results and discards late results, including
their unclaimed capabilities. Capabilities already delivered to a caller remain
owned by that caller.

Detachment continues the shared host observation in a background task, so output
readers and filesystem-capable calls still make progress, even without a result
consumer. Physical disposal of an unsettled host observer waits for settlement;
a call that never settles can retain that observer. `ToolInvocation::cancel`
remains an explicit invocation cancellation request while the observer exists.
After physical disposal, `cancel` is a no-op. Closing or dropping local outputs
does not issue an invocation cancellation request.

## File response headers

Live filesystem bindings and HTTP router static files can attach an ordered list
of response headers. Use the same `(source, target)`-style pair syntax as file
mappings, with a header name followed by its value:

```rust,ignore
#[agent_definition(
    mount = "/files/{owner}",
    filesystem_bindings = [("/*", "/public/$1")],
    file_response_headers = [("content-security-policy", "default-src 'none'"), ("referrer-policy", "no-referrer")]
)]
trait Files { /* ... */ }

#[http_router(
    name = "Site",
    mount = "/",
    static_files = [("/*", "/site/$1")],
    file_response_headers = [("content-security-policy", "default-src 'self'")]
)]
impl HttpRouter for Site { /* ... */ }
```

Omitting `file_response_headers` emits an empty list.

## Tool middleware

`#[tool_middleware]` and `#[universal_tool_middleware]` accept `parameters = P` for statically typed installation parameters. `P` must implement the SDK schema conversion traits. For monomorphic middleware, the declared `constructor` has signature `fn(P) -> Self`; universal middleware receives `P` as its first function argument. Without `parameters`, constructors remain zero-argument and universal functions have no parameter value.

Generated typed underlying proxies provide awaited command methods and `start_<command>(...)`. Each started `TypedUnderlyingInvocation` has independent `get()`, public optional `stdout` and `stderr`, and `cancel()`, so calls may overlap and results and outputs may be observed in any order. Universal `UnderlyingTool` provides the corresponding `start_with(...)`; `invoke(...)` remains the convenient awaited form.

Sequential and concurrent `get()` calls on the same observer share one host observation and return the cached terminal result, including errors. This does not duplicate or rewind either output. Underlying `Cancelled` and `ResourceExhausted` errors remain distinguishable to middleware code; they become `ConstraintViolation` only when forwarded as the middleware's own wire result.

For structural-subtype and nominal compatibility, every inner tool error must be declared by the expected tool with a compatible payload. Expected-only errors are allowed; inner-only errors are rejected. Strict equality requires matching error vocabularies.

Returning from the handler revokes new admissions but does not implicitly cancel admitted calls. Dropping a result observer releases observation rather than cancelling the invocation; call `cancel()` explicitly when intended. The SDK disposes abandoned observers and streams.

Universal middleware also receives the invocation's optional stdout and stderr `OutputStream`s. For pass-through, use `invoke_forwarding_outputs(command_path, input, stdin, stdout, stderr)`. Typed started calls use `get_forwarding_outputs(stdout, stderr)`. These helpers copy each readable underlying output into its matching host writer concurrently with the structured result, finish each after clean EOF, and fail it on forwarding errors without relabeling or serializing the channels.
