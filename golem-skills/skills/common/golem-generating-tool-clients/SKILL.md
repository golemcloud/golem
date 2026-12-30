---
name: golem-generating-tool-clients
description: "Generates typed clients for existing built-in functions (tools) and MCP imported functions. Use when selecting function releases or imports, generating clients with golem build, or wiring generated clients into Rust, TypeScript, Effect, Scala, MoonBit, or Go consumers."
---

# Generate typed clients for existing functions

Use a generated client to call an existing function without copying its schema into the
consumer. Add the function to the consumer's `dependencies.tools` in `golem.yaml`.
`golem build` automatically generates its client in the consumer's language, like
an actor client selected through `dependencies.agents`. Import that client into
the consumer and configure its function binding separately.

## Dependencies and function bindings

Prefer `components.<consumer>.dependencies.tools` for a typed function client. Keep
the consumer's language template: the build uses it to select the generator.
For a custom template, set `componentTemplates.<template-name>.guestLanguage`
and apply that template to the consumer. No additional
`bridge.<language>.internal.tools` entry is needed.

These manifest entries have different roles:

| Entry | Role |
|-------|------|
| Top-level `tools.<name>` | Selects a registry release, including a native release, or local implementing component; MCP imported names need no declaration |
| `components.<consumer>.dependencies.tools` | Requests automatic client generation during `golem build`; local providers build before their consumers |
| `components.<consumer>.tools` or an actor's `tools` | Binds the function for runtime invocation; a binding alone does not request generation |

A dependency does not add a runtime binding. A binding does not generate a client
or wire a generated package into the consumer's compiler configuration. Neither
replaces the caller's runtime permissions or the deployer's authority. The build
does not scan source code to infer dependencies from function calls.

For a function defined in another component, declare the provider and depend on the
function's name:

```yaml
tools:
  echo:
    component: my-app:provider

components:
  my-app:consumer:
    dependencies:
      tools: [echo]
    tools: [echo]
```

Keep both components' existing directories and language templates. A structured
dependency `{ component: 'my-app:provider', name: echo }` also identifies a local
function. Do not add a guest-client dependency on the consumer itself: self-dependencies
are rejected. For a definition owned by the same component, use the language SDK's
definition-owned client described in its call-tool guide.

Run commands from the application root. The examples assume the selected
environment is `local`. To select it explicitly, use
`golem --environment local build --yes` or the same global option before other
commands.

## Generate a built-in function client

This example uses a TypeScript component in `consumer/` and the built-in `bash`
release. Keep the component's existing templates and build settings. Merge these
entries into the application manifest:

```yaml
tools:
  bash:
    release:
      account: builtin-tool-owner@golem.cloud
      name: bash
      version: "0.4.0"
    filesystemAccess: allowed

components:
  my-app:consumer:
    dir: consumer
    templates: ts
    dependencies:
      tools: [bash]
    tools: [bash]
```

The dependency generates the TypeScript client. The component list exposes `bash` to its actors; the declaration permits filesystem access. Use an actor list when only one actor needs the function. Omission inherits reachability; explicit lists replace it completely, including environment defaults. Templates and presets follow the same rule. Reachability does not replace runtime permissions or the deployer's authority. Put function-specific `parameters`, implementation component local `config`, middleware, `initialCard`, filesystem policy, and readable key scopes on the declaration, never on a caller entry. Binding `parameters` and provision `config` are distinct fields.

The release declaration selects the registry metadata used for generation. A build
can create the environment grant needed to read that metadata; the CLI shows the
grant plan before applying it. Authenticate to the selected server with an account
that can make those grant changes. The release must exist on that server.

Deployment defaults select reachability, not implementations or client generation. Default Bash requires an explicit pinned `tools.bash.release`; the CLI never creates an implicit release. Opt out through environment defaults or an explicit caller list that omits Bash. A native implementation in the server does not replace the declaration.
To select a native release, declare its release explicitly and create an ordinary
environment grant. Native releases have no automatic grant lifecycle. Each
declaration supplies shared configuration and reachability; an alias cannot widen
`configKeysReadable` beyond the host descriptor's readable scope.

Generate before adding the new import to consumer code:

```shell
golem build --yes
```

With the default temporary directory, the TypeScript source is
`golem-temp/bridge-sdk/ts/internal/bash-tool-guest-client/bash-tool-guest-client.ts`.
The generator also writes `package.json` and `tsconfig.json`. It does not publish
this package to npm.

For a consumer in `consumer/`, merge this source alias and include pattern into
`consumer/tsconfig.json`. Preserve its other paths and include entries:

```json
{
  "compilerOptions": {
    "paths": {
      "bash-tool-guest-client": [
        "../golem-temp/bridge-sdk/ts/internal/bash-tool-guest-client/bash-tool-guest-client.ts"
      ]
    }
  },
  "include": [
    "src/**/*.ts",
    "../golem-temp/bridge-sdk/ts/internal/bash-tool-guest-client/*.ts"
  ]
}
```

Call the generated client inside an actor method:

```typescript
import { BashClient } from 'bash-tool-guest-client';

const run = BashClient.newClient().run("printf 'hello\\n'", '', 600);
const { result, stdout, stderr } = await run.collect();
if (result.status === 'rejected') throw result.reason;
if (stdout.status === 'rejected') throw stdout.reason;
if (stderr.status === 'rejected') throw stderr.reason;
const text = (bytes?: Uint8Array) => new TextDecoder().decode(bytes);
if (result.value.exitCode !== 0) {
  throw new Error(`bash exited with ${result.value.exitCode}: ${text(stderr.value)}`);
}
return text(stdout.value);
```

The generated arguments are positional: `script`, `cwd`, and `timeout` in seconds.
Pass all three. The empty `cwd` selects the default working directory. Bash
streams the script's stdout and stderr while it runs, so `run` starts an
invocation synchronously; its result holds only `exitCode` and `cwd`.
`collect()` drains both outputs concurrently; read `run.stdout` and `run.stderr`
to see output as it arrives. A nonzero shell exit code is a result, distinct from
a declared function or RPC failure.

Run `golem build --yes` again to compile the consumer, then
`golem deploy --yes` to deploy the release selection, binding, and consumer.

## Generate an MCP imported function client

Start with an MCP server that advertises a tool through `tools/list`. This example
assumes an upstream command named `catalog.lookup` with an `inputSchema` containing
required string `item-id` and optional boolean `includeHistory`, no additional
properties, and an `outputSchema` containing string `id` and integer `revision`.
Do not reproduce those schemas in consumer code: discovery supplies them.

Merge the following into a TypeScript application's manifest. Replace the example
URL with the server's Streamable HTTP endpoint:

```yaml
mcp:
  imports:
    local:
      - name: catalog
        url: https://tools.example.com/mcp
        include: [catalog-lookup]

components:
  my-app:consumer:
    dir: consumer
    templates: ts
    dependencies:
      tools: [catalog-lookup]
    tools: [catalog-lookup]
```

Upstream names are sanitized to kebab-case before filtering: `catalog.lookup`
becomes `catalog-lookup`. An import `prefix: remote` would make the canonical name
`remote-catalog-lookup`; change the dependency and binding to
that name too. Application declarations, including explicitly selected native releases,
take precedence over imported names, and earlier imports take precedence over later imports. No top-level
`tools.catalog-lookup` declaration is needed.

Select the environment whose import list you configured. The CLI resolves the
current manifest's imports through that environment before generating clients,
not through an older deployment. The server needs access to the MCP endpoint and
usable metadata. The endpoint must accept the supported MCP import protocol
described in the MCP imports reference; reachability alone is not enough.
The calling actor also needs network permission for that endpoint
and, for OAuth refresh, the token endpoint.

For an OAuth-protected import, configure its `securityScheme`, create the selected
environment and security scheme, and complete consent before generation:

```shell
golem api mcp-import authorize catalog --manifest
# Open the printed URL, then copy the full callback URL.
golem api mcp-import complete catalog --manifest '<callback-url>'
golem api mcp-import status catalog --manifest
```

The name is optional CLI metadata, unique within the environment. Without a name,
select the import by its exact resolved full URL. If several imports use the same
URL, add distinct names and select one. Output uses the declaration's name even
when selected by URL; unnamed imports have `"import": null` in structured output.
The CLI never echoes the import URL. For unnamed OAuth imports, replace
`'<import-url>'` in the printed completion command with the original exact URL;
keep the printed `--revision` or `--manifest` option.
These commands do not add imports;
declaring an OAuth-protected upstream does not authorize it. Keep the import
configuration and its rendered environment variables unchanged during consent. For bearer or
basic authentication, use environment-variable templates for secret values, not
literal credentials in committed manifests. For example, set `auth.bearer` to
`"{{ MCP_TOKEN }}"` and supply `MCP_TOKEN` in the CLI environment. Generated clients
contain neither credentials nor the MCP URL.

Run `golem build --yes` before adding the new consumer import. The generated source
is `golem-temp/bridge-sdk/ts/internal/catalog-lookup-tool-guest-client/catalog-lookup-tool-guest-client.ts`.
Wire it into `consumer/tsconfig.json` as above, replacing the package and file name.

For this upstream schema, call the generated client from an actor method:

```typescript
import { CatalogLookupClient } from 'catalog-lookup-tool-guest-client';

const invocation = CatalogLookupClient.newClient().catalog_lookup(false, 'item-123');
const collected = await invocation.collect();
if (collected.result.status === 'rejected') throw collected.result.reason;
if (collected.stdout.status === 'rejected') throw collected.stdout.reason;
if (collected.stderr.status === 'rejected') throw collected.stderr.reason;

const result = collected.result.value;
const text = collected.stdout.value === undefined
  ? ''
  : new TextDecoder().decode(collected.stdout.value);
return { id: result.structured.id, text };
```

The generated method name and argument order come from the projected definition;
inspect the generated signature for your server. Here the method starts a streaming
invocation synchronously. `collect()` drains stdout and stderr concurrently and
preserves each outcome separately from the result. Check all three settlements.
Stderr bytes alone do not mean failure.

MCP results have `structured` and `content`. With `outputSchema`, `structured` has
the generated schema type; otherwise it is optional JSON text. A single text,
image, or audio block uses stdout and a content descriptor. Multiple blocks and
resources remain ordered in `content`. Do not assume every MCP call returns text,
or discard `content` in an application that needs those blocks. Rebuild the
consumer and deploy the import and binding with `golem deploy --yes`.

## Other supported languages

Function clients are internal guest bridges. The consumer's `rust`, `ts`, `effect`,
`scala`, `moonbit`, or `go` language template selects its dependency client generator.
With default paths, dependencies generate under
`golem-temp/bridge-sdk/<language>/internal/<tool-name>-tool-guest-client/`.

| Language | Generated files and consumer entry point for `bash` | Consumer wiring |
|----------|---------------------------------------------------|-----------------|
| TypeScript | `bash-tool-guest-client.ts`; `BashClient.newClient()` | Source alias and include pattern as above |
| Effect | `bash-tool-guest-client.ts`; exported `client` | Source alias and include pattern; use the Effect SDK |
| Rust | `Cargo.toml`, `src/lib.rs`; `bash_tool_guest_client::BashClient::new()` | Local Cargo path dependency |
| Scala | sbt project; `golem.bridge.client.bash.BashClient()` | Include the generated Scala sources in the consumer build |
| MoonBit | `moon.mod`, `moon.work`, `client/moon.pkg`, `client/client.mbt`; `@bash.BashClient::new()` | Add the generated module to the application's `moon.work`, import `bash-tool-guest-client@0.0.1` in `moon.mod`, and import `bash-tool-guest-client/client` in `moon.pkg` |
| Go | Go module `golem.local/bridge/bash-tool-guest-client`; `bash.Run.Call(func(a *bash.RunArgs) { a.Script = ... })` | `require` and `replace` of the generated module in the consumer's `go.mod` |

Use the language's call-tool guide for invocation and error handling:
`golem-call-tool-ts`, `golem-tools-middleware-effect`, `golem-call-tool-rust`,
`golem-call-tool-scala`, `golem-call-tool-moonbit`, and `golem-call-tool-go`.

## Explicit bridge generation

Use `bridge.<language>.internal.tools` only when you need a generation target
separate from the consumer's dependency, such as another language or output
directory. Do not repeat the dependency selection in ordinary consumer examples.

```yaml
bridge:
  rust:
    internal:
      tools: [bash]
```

An explicit bridge `outputDir` changes this target to
`<outputDir>/<tool-name>-tool-guest-client/`; component dependency targets retain
the default dependency path. An explicit selection does not add a runtime binding.
Use `golem build`, not a function selector on `golem generate-bridge`: that command
does not expose one.

## Regenerate and troubleshoot

After changing a selected release or an upstream function definition, run
`golem build --yes` again and adapt the consumer to the generated signatures.
The generation cache includes the selected release and metadata identity. Never
edit the generated client or copy a stale schema to bypass discovery. Use
`golem build --yes --force-build` when diagnosing stale build output.

| Failure | What to check |
|---------|---------------|
| Default `bash` has no generated client | Declare its release and add it to the consumer's function dependencies; deployment defaults are not build selections |
| Release metadata cannot be read | Check release coordinates, selected server/environment, and authority to reconcile its grant |
| An imported name cannot be resolved | Check the upstream list, sanitized name, prefix, filter, precedence, and selected environment |
| MCP metadata or consent is missing | Make the endpoint reachable and complete OAuth consent for the exact manifest target |
| Unsupported protocol version | Check that the upstream endpoint accepts the supported MCP import protocol; discovery fails before client generation |
| The compiler cannot resolve the client package | Check the generated directory and consumer source alias or local dependency |
| Generation works but invocation is denied | Deploy the function binding and check the actor's function/resource permissions separately |

## Related Skills

- `golem-edit-manifest` for manifest configuration
- `golem-build` and `golem-troubleshoot-build` for build options and diagnostics
- `golem-configure-mcp-server` for exporting Golem functions to MCP, rather than importing them

## Reference

- [Application manifest](https://learn.golem.cloud/next/app-manifest) for release declarations, bindings, default functions, and bridge selectors
- [MCP imports](https://learn.golem.cloud/next/invoke/mcp#importing-tools-from-another-mcp-server) for discovery, consent, authentication, and metadata refresh
- [Function authoring](https://learn.golem.cloud/next/develop/tool-authoring#drain-output-attachments-concurrently) for independent output channels
- [Function security](https://learn.golem.cloud/next/develop/tool-security) for function and resource permissions
