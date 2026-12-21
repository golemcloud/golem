---
name: golem-tools-middleware-effect
description: Defines and calls Golem functions (tools) and attaches Effect-native typed or universal middleware. Use for generated built-in or MCP imported clients, function providers, and middleware composition.
---

# Effect functions and middleware

## Call an existing function through a generated client

Load `golem-generating-tool-clients` to select a built-in release or MCP import.
Add the function to the Effect component's `dependencies.tools`; `golem build`
automatically generates its Effect client. Configure its runtime binding separately,
then wire the generated source into the consumer's TypeScript paths and includes.
No explicit bridge selection is needed for the dependency.
Call the built-in `bash` release `0.4.0` from an Effect actor method:

```typescript
import { Effect, Result } from 'effect';
import { client as bash } from 'bash-tool-guest-client';

const program = Effect.scoped(Effect.gen(function* () {
  const run = yield* bash.run("printf 'hello\\n'", '', 600);
  const collected = yield* run.collect;
  const result = collected.result.pipe(Result.getOrThrow);
  const stdout = collected.stdout.pipe(Result.getOrThrow);
  if (result.exitCode !== 0) return yield* Effect.die(`bash exited ${result.exitCode}`);
  return new TextDecoder().decode(stdout);
}));
```

Bash streams the script's stdout and stderr while it runs, so `run` starts an
invocation; its result holds only `exitCode` and `cwd`. Check the exit code when a
nonzero shell exit should fail the method. Start and collect the invocation inside
`Effect.scoped`. The collector preserves the result and both output outcomes
independently; read `run.stdout` and `run.stderr` as `Stream`s to see output as it
arrives.
Generated calls fail with `ToolRuntimeError<E>` and require the function runtime;
they do not call the MCP server directly.

## Define a function and attach middleware

Build a definition with `Tool.toolDefinition(name).body(...)`. A provider finishes it with `.implement({ camelCaseName: handler })`; a caller uses `Tool.client(definition)`. Handlers and clients return Effects and stream stdin/stdout/stderr with independent Effect `Stream` values. Drain both outputs concurrently when both are declared.

Use `Middleware.typed({ name, parameters: Middleware.NoParameters, presented, handler })` when the presented function shape is known. Use the universal middleware API for schema-agnostic, shape-preserving policy. Universal middleware can be installed environment-wide or on selected declarations; typed (monomorphic) middleware can only be installed on declarations. Caller name lists cannot override middleware. Forward input, output, permission cards, and streams at most once; capability handles are affine. Golem checks each underlying call against the calling actor's function permissions, using the command and arguments the next layer receives, so an adapter that changes them needs the actor to hold grants for both forms.

The default world supports ordinary, standalone-middleware, and combined components. Standalone middleware can be attached and deployed independently; unused actor and function discovery returns empty lists.

## Prompt hints and environment defaults

Set `.promptHint('Use this command to report status.')` on the command body builder. The hint belongs only to that body; it does not inherit from a parent or apply to siblings. Bodyless groups cannot carry a hint. Omission differs from an explicitly empty string. This is discovery metadata, not MCP prompt serving.

Use `.option('cwd', Schema.String, { env: 'PWD', default: '/' })` and `.flag('verbose', { env: 'VERBOSE' })` on the body builder; `.globalOption` and `.globalFlag` accept the same environment annotation. These annotations declare environment fallback metadata. For command-line parsing with a supplied call environment, an explicit argument wins over the named variable, which wins over the declared default. The metadata does not read host environment variables or make Bash forward exported variables; Bash integration is not yet implemented. Typed clients and MCP do not supply a shell environment.

## Declare function HTTP routes

```typescript
import { Http, Tool } from '@golemcloud/effect-golem';
import { Schema } from 'effect';

const report = Tool.toolDefinition('report', { http: Http.mount('/reports') })
  .command('status', (c) =>
    c.http(Http.get('/status/{id}')).body((b) => b.positional('id', Schema.String)),
  )
  .command('admin', (c) =>
    c.http(Http.prefix('/admin')).command('purge', (p) =>
      p.http(Http.delete('/purge/{id}')).body((b) => b.positional('id', Schema.String)),
    ),
  );
```

A mount enables declarations, not automatic exposure. Each nonroot ancestor needs an endpoint or prefix. Prefixes emit no route, while parent endpoints also supply their suffix to children. Names and aliases do not supply path segments. This example declares `GET /reports/status/{id}` and `DELETE /reports/admin/purge/{id}`.

Endpoint options include `routeId`, `headers`, `responseHeaders`, `mode`, and `durableStreams`. Bind declared inputs with query templates such as `?format={format}` or `headers: { 'X-Token': 'token' }`. GET, HEAD and DELETE implicitly bind remaining eligible inputs from query parameters. Path captures require scalar values; query and header sources reject body-only complex values. Mount/prefix captures must name globals in scope. Plain stdin routes cannot leave required inputs in the JSON body. Platform-managed response headers and actor-only auth, CORS and system path variables are rejected for functions.

An omitted mode resolves to `durableStreams` for a non-idempotent command with any declared standard stream, otherwise `plain`. Only the selected command's own annotation controls idempotence. Explicit mode wins. Default route IDs are dot-separated canonical command paths. HTTP declarations do not change invocation compatibility and do not implement serving.
