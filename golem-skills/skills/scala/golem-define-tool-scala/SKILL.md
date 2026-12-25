---
name: golem-define-tool-scala
description: "Defines and implements a typed Golem function (tool) in Scala. Use when creating a function provider or command schema."
---

# Define a Golem function in Scala

Annotate the definition trait and implementation class. The build plugin generates registration,
metadata, and typed client sources:

```scala
import golem.runtime.annotations.{toolDefinition, toolImplementation}

@toolDefinition(version = "1.0.0")
trait Echo {
  def echo(value: String): String
}

@toolImplementation()
final class EchoImpl extends Echo {
  override def echo(value: String): String = value
}
```

Use `@arg`, `@command`, `@constraint`, `@result`, and `@annotations` when the command-line surface
needs explicit metadata. Custom values require `zio.blocks.schema.Schema`. Keep
`scalacOptions += "-experimental"` enabled for macro annotations and never edit generated client
or registration sources.

## Prompt hints and environment defaults

Import `golem.runtime.annotations.prompt` and put `@prompt("Use this command to report status.")` on the function method. The hint belongs only to that command body; it does not inherit from a parent or apply to siblings. Bodyless subtree declarations cannot carry a hint. Omission differs from `@prompt("")`. This is discovery metadata, not MCP prompt serving.

Use method annotations `@arg("cwd", scope = "option", env = "PWD", default = "/")` and `@arg("verbose", kind = "flag", env = "VERBOSE")`, importing `golem.runtime.annotations.arg`. These annotations declare environment fallback metadata. For command-line parsing with a supplied call environment, an explicit argument wins over the named variable, which wins over the declared default. The metadata does not read host environment variables or make Bash forward exported variables; Bash integration is not yet implemented. Typed clients and MCP do not supply a shell environment.

## Temporary files

Each call has an empty directory `/tmp/<name>/` of its own, where `<name>` is the declared name of the function. `TMPDIR` and `TOOL_TMP` name it. The call can write there without `filesystemAccess: allowed` and without a filesystem permission. Golem deletes the directory when the call ends, so write a result that must last to another path of the actor's filesystem, which needs that access.

A rename or a hard link between `/tmp/<name>/` and any other directory fails with a cross-device error; copy the file instead. `/etc/<name>/` (`TOOL_CONFIG`) and `/mnt/<name>/` are read-only for the call, and hide the actor's files at these paths.

## Declare HTTP routes

```scala
import golem.runtime.annotations.{endpoint, toolDefinition}

@toolDefinition(mount = "/reports")
trait Report {
  @endpoint(method = "GET", path = "/status/{id}")
  def status(id: String): String
}
```

This declares `GET /reports/status/{id}`. Use `@endpoint(prefix = "/admin")` on a subtree method to supply a prefix without emitting a route. Every nonroot ancestor needs an endpoint or prefix. Names and aliases do not supply path segments; parent endpoints supply their suffix to children too. Grafting uses the parent mount, discards the child's standalone mount, and retains the child-root declaration unless the graft site overrides it.

Endpoint options include `routeId`, `mode` and `responseHeaders = Array(("X-Result", "ready"))`. Query templates such as `?format={format}` bind declared inputs; `@header("X-Token")` binds a parameter from a header. Use `@durableStreamSlot(source = "input", slot = "stdin", name = "upload", contentType = "text/plain")` or `source = "output"` with `stdout`/`stderr`, and `@durableStreams(maxConcurrentReadersPerStream = 7, maxAppendRequestsPerSecondPerStream = 11)` for shared stream options.

Path captures require scalar inputs; query/header sources reject body-only complex values. GET, HEAD and DELETE implicitly bind remaining eligible inputs from query parameters. Mount/prefix captures must name globals in scope. Plain stdin routes cannot leave required inputs in the JSON body. Function HTTP declarations reject actor auth/CORS/system variables and platform-managed response headers. Actors reject the function-only `prefix`, `routeId` and `responseHeaders` options.

Omitted mode resolves to `durableStreams` for a non-idempotent command with any declared standard stream, otherwise `plain`. Only the command's own idempotent annotation controls this default; explicit mode wins. Default route IDs are dot-separated canonical command paths. These declarations do not change invocation compatibility or implement serving.
