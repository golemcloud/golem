---
name: golem-call-tool-go
description: "Calls a Golem function (tool) from a Go actor (agent). Use when invoking a function with typed arguments, through its own definition or a generated guest function client (including generated built-in or MCP imported function clients), streaming its stdin, stdout and stderr, handling declared function errors, or calling a function discovered at runtime."
---

# Call a Golem Function from Go

A Go actor calls a function's command with the command's own argument struct: `Call` starts from the declared defaults, lets you set the rest, and returns the typed result.

## Grant the Function

The calling actor must be bound to the function in `golem.yaml`:

```yaml
tools:
  greeter: {}

agents:
  AssistantAgent:
    tools: [greeter]
```

A component's name list is inherited by its actors. Omission inherits; an explicit list replaces inherited reachability, including defaults. Use `[]` to select no functions. Declaration-owned parameters, middleware, cards, filesystem policy, and key scopes cannot be overridden by a caller list (see `golem-edit-manifest`).

## A Function of the Same Component

Call the command declared with `tool.DefineTool` (see `golem-define-tool-go`):

```go
greeting, err := greeter.Greet.Call(func(a *greeter.GreetArgs) {
	a.Name = "ada"
	a.Loud = true
})
if nf, ok := greeter.ErrNotFound.Match(err); ok {
	return "no such person: " + nf.Name
}
if err != nil {
	return "", err
}
```

`fill` may be `nil` when the defaults are enough. The call goes through the runtime like any other, so the function's middleware applies. In the function's handler, `ctx.Caller().Original` is the original caller of the calling actor's invocation, and `ctx.Caller().Immediate` is the calling actor.

## A Function of Another Component

Depend on the function, and `golem build` generates a typed client for it:

```yaml
components:
  example:caller:
    dir: caller
    templates: go
    dependencies:
      tools:
        - example:provider/greeter
```

The client is `golem-temp/bridge-sdk/go/internal/greeter-tool-guest-client`, a Go module named `golem.local/bridge/greeter-tool-guest-client`. Point the calling component's `go.mod` at it:

```
require golem.local/bridge/greeter-tool-guest-client v0.0.0

replace golem.local/bridge/greeter-tool-guest-client => ../golem-temp/bridge-sdk/go/internal/greeter-tool-guest-client
```

It declares the function with `tool.DefineToolClient` and each command the same way, so calls look identical:

```go
import greeter "golem.local/bridge/greeter-tool-guest-client"

greeting, err := greeter.Greet.Call(func(a *greeter.GreetArgs) { a.Name = "ada" })
```

Names follow the command path: `Tool` (with its identity type, e.g. `GreeterTool`), `Root` for the function's own body, `Greet`, `StockShow` for `stock show`, with `<Command>Args` structs, `<Node>Globals` structs embedded in them, and `Err<Case>` error cases (`Err<Command><Case>` when two commands give one case different payloads). Defaults a Go literal can spell are filled in; set any other field yourself.

### An existing built-in function or MCP import

Load `golem-generating-tool-clients` to select a built-in release or an MCP import. Declare it, add it to the Go component's `dependencies.tools`, and select it in the caller's name list; `golem build` generates the Go client without an explicit bridge selection. Do not copy the function's schema into a `tool.DefineTool` of your own. For the built-in `bash` release `0.4.0`:

```yaml
tools:
  bash:
    release:
      account: builtin-tool-owner@golem.cloud
      name: bash
      version: "0.4.0"
    filesystemAccess: allowed

components:
  example:caller:
    dir: caller
    templates: go
    dependencies:
      tools: [bash]
    tools: [bash]
```

Point `go.mod` at `golem.local/bridge/bash-tool-guest-client` as above, then:

```go
import bash "golem.local/bridge/bash-tool-guest-client"

inv, err := bash.Run.Call(func(a *bash.RunArgs) { a.Script = "printf 'hello\\n'" })
if err != nil {
	return golem.Err[string, string](err.Error())
}
out := inv.Collect()
if out.Err != nil {
	return golem.Err[string, string](out.Err.Error())
}
if out.Result.ExitCode != 0 {
	return golem.Err[string, string](string(out.Stderr))
}
return golem.Ok[string, string](string(out.Stdout))
```

`cwd` and `timeout` keep their declared defaults (`""` and `600`) unless the call sets `a.Cwd` or `a.Timeout`. Bash streams the script's stdout and stderr while it runs, so `Call` returns an invocation; its result holds only `ExitCode` and `Cwd` (see Stdin, Stdout and Stderr below to read the outputs as they arrive). The script's exit code is part of the result, not an error: check `ExitCode` when a nonzero exit should fail the method. For an MCP import, use the generated result type rather than assuming the call returns a string.

## A Function Without Its Definition

`tool.DefineToolClient[T](name)` declares a function's shape for calling only, with the same commands, specs and error cases a definition has, but no handlers — what a generated client contains, and what to write by hand for a subset of a function:

```go
type Search struct{}

var (
	Tool  = tool.DefineToolClient[Search]("document-search")
	Query = Tool.Command[QueryArgs, QueryResult]("query", func(a *QueryArgs, s *tool.CommandSpec) {
		s.Positional(&a.Text)
	})
)
```

Calls go to the definition's name. When a deployment registers the same function under another name, target it with `Bind` and `On`:

```go
archive := Tool.Bind("archive-search")
res, err := Query.On(archive).Call(func(a *QueryArgs) { a.Text = "golem" })
```

## Stdin, Stdout and Stderr

A field bound with `Stdin` is an `io.Reader`; set it to feed the command. A required one left nil is refused before anything is sent. When the function stops reading before the reader ends, a reader that is also an `io.Closer` (an `io.PipeReader`, a file) is closed, which ends a `Read` blocked on it; a plain blocking `io.Reader` keeps its goroutine until its `Read` returns. A command declared with `OutputCommand` (it writes standard output, standard error or both) returns a running invocation instead of the result:

```go
inv, err := tools.Upper.Call(func(a *tools.UpperArgs) { a.In = strings.NewReader("hello") })
if err != nil {
	return err
}
out := inv.Collect() // out.Result/out.Err, out.Stdout/out.StdoutErr, out.Stderr/out.StderrErr
```

- `inv.Stdout()` and `inv.Stderr()` take an output (an `io.ReadCloser`) to read while the command runs; then `inv.Wait()` returns the result. Bytes on stderr do not mean the command failed.
- `Wait` drains and discards every output not taken before it, so a command never stalls on output nobody reads; taking one afterwards reads `tool.ErrOutputDrained`. An output you took is yours: read it while waiting, or a command writing more than the stream buffers stalls.
- `Collect` reads both outputs concurrently while awaiting the result. Each keeps its own outcome: `Err` for the result, `StdoutErr` and `StderrErr` for the outputs (a `*tool.OutputError` when the command failed one), so a failed output does not hide the result and a failed result does not hide what the outputs carried. `Stdout`/`Stderr` are nil for a command without that output.
- `inv.Cancel()` asks the runtime to cancel the call. To stop reading only one output, `Close` it: the command sees that output closed by its consumer, and the call, its result and the other output go on.

## Errors

A failed call returns a `*tool.CallError` (`errors.As`): its `Kind` separates the function's declared errors (`tool.CallDeclaredError`, matched with `ErrX.Match`) from rejected input, constraint violations, denials, cancellation and runtime failures. `Message` carries the detail.

## Discovered Functions

A function with no Go declaration is called through **discovery**: `reflection.DiscoverTool` returns a snapshot of the deployed function, and the client bound from it validates and packs every call against it, with canonical JSON arguments and results.

```go
greeter, found := reflection.DiscoverTool("greeter")
if !found {
	return fmt.Errorf("the greeter tool is not available to this agent")
}
client := greeter.Bind()
if cmd, known := greeter.Command([]string{"greet"}); known && cmd.Callable() {
	fmt.Println(golem.Must(cmd.Input().ToJSONSchema(true)))
	if output, hasOutput := cmd.Output().Get(); hasOutput {
		fmt.Println(golem.Must(output.ToJSONSchema(true)))
	}
}
out, err := client.Call([]string{"greet"}, map[string]any{
	"name": "ada", "loud": false, "times": 2, "title": nil,
})
var ce *tool.CallError
if errors.As(err, &ce) && ce.Kind == tool.CallDeclaredError {
	fmt.Println(ce.ErrorName, golem.Must(ce.Payload().JSON()))
}
```

- Supply the fields of the command's input record by their wire names: inherited globals, positionals, the tail (a list), options and flags. An omitted scalar option, positional with a declared default, or flag takes its declared default (a count flag takes 0), and `cmd.Input().ToJSONSchema` does not require it. Supply the tail and repeatable options explicitly.
- `client.Start(path, args, stdin)` runs a command that reads standard input or has outputs, and returns the running invocation with every output the command declares; `client.Call` discards them.
- `cmd.Input()` returns a `schema.Ref` for the input record of a callable command (`cmd.Callable()`). `cmd.Output()` returns a `golem.Option[schema.Ref]`, with `golem.None[schema.Ref]()` when there is no result. Use `Get()` and check its boolean before accessing the result schema. A `schema.Ref` packs and unpacks canonical JSON and renders JSON Schema; `tool.Command(path)`, `tool.Commands()` and `cmd.Errors()` describe the rest. Arguments that do not match fail with `*schema.ValidationError` before anything is sent. A snapshot never refreshes itself.
- `reflection.BindTool(name)` (no error; nothing is checked until a call) gives a dynamic client that forwards already packed `golem.TypedValue`s unchecked, with the same `Call` and `Start`; its `Start` takes `tool.Streams{Stdout: true, Stderr: true}` to request outputs, which must match what the command declares. Its result is a bare `schema.SchemaValue`, which `cmd.Output()` of the discovered command interprets.

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-define-tool-go` | Defining the function being called |
| `golem-agent-reflection-go` | Discovering and calling actors the same way |
| `golem-tools-middleware-go` | Intercepting function calls |
