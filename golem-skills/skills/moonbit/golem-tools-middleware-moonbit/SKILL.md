---
name: golem-tools-middleware-moonbit
description: "Defines typed or universal Golem function (tool) middleware in MoonBit. Use for validation, policy, auditing, or function adapters."
---

# Function middleware in MoonBit

For typed middleware, annotate an empty struct and implement async methods whose first parameter is
the generated underlying. `Echo` must be a same-package `#derive.tool` declaration; see
`golem-define-tool-moonbit`.

```moonbit
#derive.tool_middleware("echo-policy", presented="Echo")
struct EchoPolicy {}

pub async fn EchoPolicy::echo(
  underlying : EchoUnderlying,
  value : String,
) -> Result[String, @toolMiddleware.ToolInvokeError[@tool.NoToolError]] {
  underlying.echo(value)
}
```

Set `expected="OtherTool"` for an adapter and translate its values and errors. Use
`#derive.universal_tool_middleware` on an async free function only when arbitrary function metadata and
raw carriers are required. MoonBit async functions use no `await` keyword. The underlying function is
valid only during this middleware invocation and may be called zero, one, or multiple times. Raw
input/result carriers and owned stream or permission-card handles are take-once: do not reuse a
transferred carrier or let invocation-scoped resources escape. Golem checks each underlying call against the calling actor's function permissions, using the command and arguments the next layer receives, so an adapter that changes them needs the actor to hold grants for both forms.

## Run on each call, or let a reused result skip the middleware

Golem can reuse the result of a read-only command that declares a TTL. Middleware still runs on each
call by default, also when the result of the function is reused, so audits, approvals and rate limits
see every call. Set `skip_on_cache_hit=true` in `#derive.tool_middleware(...)` or `#derive.universal_tool_middleware(...)`
only if nobody depends on the middleware running, for example when it only reformats a result.

Golem then stores the result of the middleware too, if each call that the middleware made to the
underlying function had a reusable result, and the stored result expires with the first of them. A
later call skips this middleware only if every middleware between it and the function also allows it.
