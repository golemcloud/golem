---
name: golem-define-tool-go
description: "Defines and implements a typed Golem function (tool) in Go. Use when creating a function provider, a command tree with positionals, options, flags and globals, declared function errors, or commands streaming stdin, stdout and stderr in a Go Golem project."
---

# Define a Golem Function in Go

A **function** is a CLI-shaped callable unit: a command tree whose commands take arguments and return a result. It is declared from package-level vars, like an actor: the function, its error cases and its commands. A command's arguments are an ordinary Go struct, and its spec binds each field to the command line once.

## Definition

```go
package greeter

import (
	"github.com/golemcloud/golem/sdks/go/golem"
	"github.com/golemcloud/golem/sdks/go/golem/tool"
)

// Greeter is the function's identity type: its commands, errors and middleware
// carry it, so one function's command cannot be used where another's is expected.
type Greeter struct{}

var Tool = tool.DefineTool[Greeter]("greeter", tool.Spec{
	Version: "1.0.0",
	Summary: "Greets people",
})

// A declared failure: part of the command's contract, with a typed payload.
type NotFound struct{ Name string }

var ErrNotFound = tool.DefineToolError[NotFound](Tool, "not-found", tool.ErrorSpec{
	Kind: tool.UsageError, ExitCode: 2, Summary: "no such person",
})

type GreetArgs struct {
	Name  string
	Loud  bool
	Times int32
	Title golem.Option[string]
}

var Greet = Tool.Command[GreetArgs, string]("greet", func(a *GreetArgs, s *tool.CommandSpec) {
	s.Doc("Greet someone")
	s.Positional(&a.Name).ValueName("NAME").Doc("who to greet")
	s.Flag(&a.Loud).Short('l')
	s.Option(&a.Times).Short('n').Default(1)
	s.Option(&a.Title)
	s.Raises(ErrNotFound)
})
```

The wire name is the field name in kebab case (`Times` → `times`, `GitDir` → `git-dir`); `.Name("…")` overrides it. Every binding, output and stdin takes `.Doc(summary)` and `.Description(text)`. The field's type decides the shape:

| Field | Bound with | Shape |
|---|---|---|
| `T` | `Positional`, `Option` | Required, unless it has a `.Default(v)` |
| `golem.Option[T]` | `Positional`, `Option` | Optional |
| `[]T` | `Tail` | The variadic positional after the fixed ones: `.Min`, `.Max`, `.Separator("--")`, `.Verbatim()` |
| `[]T` | `List` | `--inc a --inc b`; `.Delimited(',')` takes `--inc a,b`, `.Either(',')` both; `.Default(nil)` publishes an empty default |
| `map[K]V` | `Map` | `-l k=v`; `.LastKeyWins()` instead of rejecting a repeated key; `.Default(map[K]V{})` |
| `bool` | `Flag` | A switch; `.Negatable()` adds `--no-<name>`, `.Default(true)` |
| `uint32` | `CountFlag` | `-vvv`; `.Max(3)` |
| `io.Reader` | `Stdin` | The command's standard input; `.Optional()`, `.Mime(…)` |

The handler reads who invoked the command with `ctx.Caller()`. A `golem.Principal` or `golem.Caller` field is a definition error.

A function that cannot work without a filesystem binding says so with `tool.Spec{RequiresFilesystem: true}`; that declares the need, it does not grant access.

Every exported field must be bound; a mistake — an unbound field, a field bound twice, a pointer into another struct — is a definition error, reported by `golem.DefinitionErrors()` and at deploy.

Other command settings: `s.Description`, `s.Example`, `s.Aliases`, `s.ResultDoc`, `s.Formatter("json", "summary")` / `s.Formatters(…)` / `s.DefaultFormatter`, and the annotations `s.ReadOnly()` (optionally with a [TTL](#reuse-the-results-of-a-read-only-command)), `s.Destructive()`, `s.Idempotent()`, `s.OpenWorld()`.

## Reuse the results of a read-only command

Declare a time-to-live (TTL) on a read-only command to let Golem reuse its result:

```go
s.ReadOnly(golem.CacheFor(30 * time.Second))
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

Call `s.PromptHint("Use this command to greet someone.")` inside the command spec. The hint belongs only to that command body; it does not inherit from a parent or apply to siblings. Bodyless groups cannot carry a hint. Omission differs from `s.PromptHint("")`. This is discovery metadata, not MCP prompt serving.

For the definition above, use `s.Option(&a.Times).Short('n').Default(1).Env("GREET_TIMES")` and `s.Flag(&a.Loud).Short('l').Env("GREET_LOUD")` in place of their existing bindings. `.Env` also supports list, map, and count-flag bindings. These annotations declare environment fallback metadata. For command-line parsing with a supplied call environment, an explicit argument wins over the named variable, which wins over the declared default. The metadata does not read host environment variables or make Bash forward exported variables; Bash integration is not yet implemented. Typed clients and MCP do not supply a shell environment.

## Implementation

```go
var _ = Greet.Handle(func(ctx *tool.Context, a GreetArgs) (string, error) {
	if a.Name == "nobody" {
		return "", ErrNotFound.New(NotFound{Name: a.Name})
	}
	greeting := "hi " + a.Name
	if a.Loud {
		greeting = strings.ToUpper(greeting)
	}
	return strings.Repeat(greeting+"\n", int(a.Times)), nil
})
```

Handlers can live in an `impl` package; blank-import it from `main.go`, the same as an actor's. A component can export functions without defining any actor.

- Return a declared case with `ErrX.New(payload)` (`golem.Unit` for none). Returning a case the command did not list in `s.Raises`, or a malformed result, fails as an invalid result. An unclassified returned error, such as `errors.New("disk full")`, or an ordinary panic traps the component. Use declared errors or SDK rejections for expected failures.
- Reject the call itself with `tool.InvalidInput(format, args...)` or `tool.ConstraintViolation(format, args...)`; the caller sees a `*tool.CallError` of that kind.
- Use `golem.Unit` as the result type for a command that returns nothing.
- Use `golem.ProcessExitStatus` as the result type for a command that completes with a shell status: `return golem.ProcessExitStatus{ExitCode: 2}, nil`. The built-in Bash function takes `ExitCode` as the command's `$?`, while stdout stays the command's output. A nonzero status is a completed command, not an error; use a declared case for a failure.

## Command Tree and Globals

```go
type StockGlobals struct{ Warehouse string }

var Stock = Tool.Group("stock").Doc("Query stock levels").
	Globals[StockGlobals](func(g *StockGlobals, s *tool.GlobalsSpec) {
		s.Option(&g.Warehouse).Short('w').Default("main")
	})

type ShowArgs struct {
	StockGlobals // every command below a node with globals embeds them
	Item    string
	JSON    bool
	YAML    bool
}

var Show = Stock.Command[ShowArgs, string]("show", func(a *ShowArgs, s *tool.CommandSpec) {
	s.Aliases("get")
	item := s.Positional(&a.Item)
	json, yaml := s.Flag(&a.JSON), s.Flag(&a.YAML)
	s.Mutex(json, yaml)
	s.Implies(json, s.Present(&a.Warehouse))
	s.Forbids(item.ValueIs("secret"), yaml)
})
```

Globals are options and flags only; each command embeds the globals of every node on its path, the function's own included. `Tool.Body[Args, Out](spec)` declares what the function (or a group) does when invoked without a subcommand.

Constraints refer to bindings, `binding.ValueIs(v)` or, for any field including an inherited global, `s.Present(&a.F)` / `s.ValueIs(&a.F, v)`: `RequiresAll`, `RequiresAny`, `AllOrNone`, `Mutex`, `MutexGroups(s.AllOf(…), …)`, `Implies(lhs, rhs)` and `Forbids(lhs, …)`, with `s.AllOf`/`s.AnyOf` to group references.

### Restricting Arguments

An argument takes the same `golem` struct tag as an actor parameter (see `golem-add-agent-go`), or setters on its binding. The host checks the restrictions before the command runs:

```go
type ResizeArgs struct {
	Width  uint32
	Format golem.Text `golem:"regex=^(png|jpeg)$"`
	Tags   []golem.Text
}

var Resize = Tool.Command[ResizeArgs, string]("resize", func(a *ResizeArgs, s *tool.CommandSpec) {
	s.Positional(&a.Width).Range(1, 4096).Unit("px")
	s.Option(&a.Format) // restricted by its tag
	s.List(&a.Tags).MaxLength(20)
})
```

The setters are `Range(min, max)`, `MinValue`, `MaxValue` and `Unit` for numbers and quantities, typed as the argument. `Languages`, `MinLength`, `MaxLength` and `Regex` apply to `golem.Text`, and `Mime`, `MinBytes` and `MaxBytes` to `golem.Binary`. `golem.Path` takes `Direction(golem.PathOutput)`, `PathKind(golem.PathFile)`, `Mime` and `Extensions`; `golem.URL` takes `Schemes` and `Hosts`. A restriction that does not fit the argument's type fails the function definition.

## Stdin, Stdout and Stderr

A command that writes standard output, standard error or both is declared with `OutputCommand`, and its spec declares which; its handler gets a `*tool.OutputContext`:

```go
type UpperArgs struct{ In io.Reader }

var Upper = Tool.OutputCommand[UpperArgs, golem.Unit]("upper", func(a *UpperArgs, s *tool.CommandSpec) {
	s.Stdin(&a.In).Mime("text/plain")
	s.Stdout().Mime("text/plain").Required()
	s.Stderr().Doc("skipped lines")
})

var _ = Upper.Handle(func(ctx *tool.OutputContext, a UpperArgs) (golem.Unit, error) {
	scanner := bufio.NewScanner(a.In)
	for scanner.Scan() {
		if scanner.Text() == "" {
			fmt.Fprintln(ctx.Stderr(), "skipping an empty line")
			continue
		}
		if _, err := io.WriteString(ctx.Stdout(), strings.ToUpper(scanner.Text())+"\n"); err != nil {
			return golem.Unit{}, err
		}
	}
	return golem.Unit{}, scanner.Err()
})
```

- `s.Stdout()` and `s.Stderr()` return the stream's spec: `.Doc`, `.Mime`, and `.Required()`. An output is optional unless required: a caller may leave it out, and then what the handler writes to it is discarded (`ctx.Stderr().Attached()` tells). A call without a required one is refused before the handler runs.
- Each output is finished independently for returned outcomes, including declared errors, invalid results and SDK rejections. An ordinary panic or unclassified returned error fails each output best effort and traps the component. Implicit cleanup cannot replace the outcome or an explicit output terminal. `ctx.Stdout().Fail(tool.OutputFailed("reason"))` ends one output with a specific cause. Writing to an output the command does not declare is an error.
- A producer failure on stdin surfaces as a `*tool.OutputError`, never as `io.EOF`. An empty stdin chunk breaks the stream protocol and rejects the invocation as invalid input.

## Temporary files

Each call has an empty directory `/tmp/<name>/` of its own, where `<name>` is the declared name of the function. `TMPDIR` and `TOOL_TMP` name it. The call can write there without `filesystemAccess: allowed` and without a filesystem permission. Golem deletes the directory when the call ends, so write a result that must last to another path of the actor's filesystem, which needs that access.

A rename or a hard link between `/tmp/<name>/` and any other directory fails with a cross-device error; copy the file instead. `/etc/<name>/` (`TOOL_CONFIG`) and `/mnt/<name>/` are read-only for the call, and hide the actor's files at these paths.

## Declare HTTP Routes

Set `tool.Spec{HTTP: &golem.Mount{Path: "/reports"}}` on the function, then declare routes in command specs:

```go
type StatusArgs struct{ ID string }

var Status = Tool.Command[StatusArgs, string]("status", func(a *StatusArgs, s *tool.CommandSpec) {
	s.Positional(&a.ID).Name("id")
	s.HTTP(golem.GET("/status/{id}"))
})

var Admin = Tool.Group("admin", golem.HTTP(golem.Prefix("/admin")))
```

With that mount, `Status` declares `GET /reports/status/{id}`. `Admin` supplies a prefix but emits no route. Each nonroot ancestor needs an endpoint or prefix. Names and aliases never supply path segments. A parent endpoint also supplies its suffix to descendants.

Endpoint options include `golem.RouteID("status")`, `golem.Header("X-Token", "token")`, `golem.ResponseHeaders(golem.FileResponseHeader{Name: "X-Result", Value: "ready"})`, `golem.WithRouteMode(golem.RoutePlain)`, and `golem.DurableStreams(golem.StreamRoute{...})`. Stream routes carry `Slots` (`Input` or `Output`, `Name`, `ContentType`), `MaxReadersPerStream`, and `MaxAppendsPerSecond`. Query templates such as `?format={format}` bind declared inputs.

Path captures require scalar inputs; query/header sources reject body-only complex values. GET, HEAD and DELETE implicitly bind remaining eligible inputs from query parameters. Mount/prefix captures must name globals in scope. Plain stdin routes cannot leave required inputs in the JSON body. Function declarations reject actor auth/CORS/system variables and platform-managed response headers.

Omitted mode resolves to Durable Streams for a non-idempotent command with any declared standard stream, otherwise plain. Only the command's own idempotent annotation controls that default; explicit mode wins. Default route IDs use the dot-separated canonical command path. These declarations do not change invocation compatibility or implement serving.

## Deploy

Declare the function in `golem.yaml`; actors that call it are bound to it there too (see `golem-call-tool-go`):

```yaml
tools:
  greeter: {}
```

```shell
golem build
golem deploy --yes
```

### Related Skills

| Skill | When to Load |
|-------|--------------|
| `golem-call-tool-go` | Calling a function from a Go actor |
| `golem-tools-middleware-go` | Wrapping function invocations with middleware |
| `golem-edit-manifest` | Function declarations and bindings in `golem.yaml` |
