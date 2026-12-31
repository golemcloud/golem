---
name: golem-tools-middleware-scala
description: "Defines typed or universal Golem function (tool) middleware in Scala. Use for validation, policy, auditing, or adapting function surfaces."
---

# Function middleware in Scala

The build plugin generates `<Tool>Middleware` and `<Tool>Underlying` from each function definition.
Extend the generated middleware trait and annotate the concrete no-argument class. The example
assumes the `Echo` definition from `golem-define-tool-scala`.

```scala
import golem.runtime.annotations.toolMiddleware
import golem.tool.ToolInvokeError
import scala.concurrent.Future

@toolMiddleware(name = "echo-policy")
final class EchoPolicy extends EchoMiddleware {
  def echo(
    underlying: EchoUnderlying,
    value: String
  ): Future[Either[ToolInvokeError[Nothing], String]] =
    underlying.echo(value).toMiddlewareResult
}
```

For adapters, extend `PresentedMiddleware.Adapter[ExpectedUnderlying]` and translate values and
custom errors. Use `@universalToolMiddleware` with `UniversalToolMiddleware` only for arbitrary function
metadata and raw `TypedSchemaValue` carriers. The underlying is invocation-scoped; never store or
return it. Forward each stream or permission card at most once. Golem checks each underlying call against the calling actor's function permissions, using the command and arguments the next layer receives, so an adapter that changes them needs the actor to hold grants for both forms.

## Run on each call, or let a reused result skip the middleware

Golem can reuse the result of a read-only command that declares a TTL. Middleware still runs on each
call by default, also when the result of the function is reused, so audits, approvals and rate limits
see every call. Set `skipOnCacheHit = true` in `@toolMiddleware(...)` or `@universalToolMiddleware(...)`
only if nobody depends on the middleware running, for example when it only reformats a result.

Golem then stores the result of the middleware too, if each call that the middleware made to the
underlying function had a reusable result, and the stored result expires with the first of them. A
later call skips this middleware only if every middleware between it and the function also allows it.
