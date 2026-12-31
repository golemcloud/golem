---
name: golem-js-runtime
description: "JavaScript runtime environment for TypeScript and Scala Golem actors (agents). Use when asking about available APIs, Node.js modules, browser APIs, module-level await, or runtime capabilities in the QuickJS-based WASM environment."
---

# Golem JavaScript Runtime (QuickJS)

Both TypeScript and Scala (via Scala.js) Golem actors compile to JavaScript and run inside a [QuickJS](https://github.com/DelSkayn/rquickjs/)-based WebAssembly runtime provided by [wasm-rquickjs](https://github.com/golemcloud/wasm-rquickjs).

## Language Support

The runtime supports **ES2020** including modules, async/await, async generators, Proxies, BigInt, WeakRef, FinalizationRegistry, and all standard built-ins (Array, Map, Set, Promise, RegExp, Date, JSON, Math, typed arrays, etc.).

## Available Web Platform APIs

The following browser/web APIs are available out of the box — no imports needed:

- **HTTP**: `fetch`, `Headers`, `Request`, `Response`, `FormData`
- **Files/Blobs**: `Blob`, `File`
- **URLs**: `URL`, `URLSearchParams`
- **Console**: `console`
- **Timers**: `setTimeout`/`clearTimeout`, `setInterval`/`clearInterval`, `setImmediate`
- **Abort**: `AbortController`, `AbortSignal`
- **Encoding**: `TextEncoder`, `TextDecoder`, `TextEncoderStream`, `TextDecoderStream`
- **Streams**: `ReadableStream`, `WritableStream`, `TransformStream`
- **Structured clone**: `structuredClone`
- **Crypto**: `crypto.randomUUID`, `crypto.getRandomValues`
- **Events**: `Event`, `EventTarget`, `CustomEvent`
- **Messaging**: `MessageChannel`, `MessagePort`
- **Errors**: `DOMException`
- **Internationalization**: `Intl` (DateTimeFormat, NumberFormat, Collator, PluralRules)

## Available Node.js Modules

These Node.js-compatible modules can be imported:

| Module | Description |
|--------|-------------|
| `node:buffer` | Buffer API |
| `node:child_process` | Constrained in-runtime JavaScript execution and bound Golem functions; no host processes |
| `node:crypto` | Hashes, HMAC, ciphers, key generation, sign/verify, DH, ECDH, X509, etc. |
| `node:events` | EventEmitter |
| `node:fs`, `node:fs/promises` | Comprehensive filesystem API (read, write, stat, mkdir, readdir, etc.) |
| `node:http`, `node:https` | HTTP client; socket-free servers through custom HTTP routers (see below) |
| `node:module` | Module utilities |
| `node:os` | OS information |
| `node:path` | Path manipulation |
| `node:perf_hooks` | Performance measurement |
| `node:process` | Process information |
| `node:punycode` | Punycode encoding |
| `node:querystring` | Query string parsing |
| `node:readline` | Readline interface |
| `node:sqlite` | Embedded SQLite (requires feature flag) |
| `node:stream`, `node:stream/promises` | Stream API |
| `node:string_decoder` | String decoding |
| `node:test` | Test runner |
| `node:timers` | Timer APIs |
| `node:url` | URL parsing |
| `node:util` | Utility functions |
| `node:v8` | V8 compatibility shim |
| `node:vm` | Script evaluation |
| `node:zlib` | Compression (gzip, deflate, brotli) |

## Stub Modules (Throw or No-op)

These modules exist for compatibility but will throw or no-op when used:

- `node:cluster`
- `node:http2`
- `node:inspector`
- `node:tls`
- `node:worker_threads`

## Unsupported Network Modules

Golem does not support `node:net`, `node:dgram` and `node:dns`. The modules load, but the worker executor refuses WASI sockets by default, so every TCP connect, UDP send, bind and DNS lookup fails. Only an operator can turn WASI sockets on, with the executor setting `agent_sockets.enabled`.

Do not use these modules, or npm packages that open raw TCP connections through them (for example `pg`, `mysql2` or `ioredis`). Use these instead:

- `fetch` or the `node:http` / `node:https` client for HTTP requests
- the Golem WebSocket API for WebSocket connections
- `golem:rdbms` for PostgreSQL and MySQL

Socket-backed servers (`net.createServer`, or `http.createServer` with a port `listen()`) do not work. To serve HTTP with an `http.createServer` request listener, mount the server as a custom HTTP router with `nodeHttpHandler` from `@golemcloud/golem-ts-sdk/http-router`.

## npm Package Compatibility

Additional npm packages can be installed with `npm install` (TypeScript) or added as Scala.js-compatible dependencies (Scala). Most packages targeting browsers or using the Node.js APIs listed above will work. Packages that depend on native C/C++ bindings or JVM-specific APIs will **not** work.

The runtime's `node:child_process` adapter can run JavaScript targets, supported Node shebang files,
and npm's simple `node <script>` command form. It also runs functions bound to the calling component:
the command name selects the function, and its arguments follow the same command schema as the Bash
function. Local Node scripts and package launchers take precedence over a function with the same name.
When a Bash function is bound, shell commands (`exec`, `execSync`, `shell: true`) that are not a plain
local Node command run in it: they see the variables `options.env` sets or removes, cannot read
stdin, and produce UTF-8 text output. Set `GOLEM_NODE_TOOL_PROCESSES` to `0`, `false`, `no` or
`off` to disable function dispatch; it is a compatibility switch, not a permission control, and function
permissions still apply. npm lifecycle scripts, including those of third-party dependencies, can
also reach the bound functions; bind only the functions a component needs, and use
`npm install --ignore-scripts` when dependency scripts should not run. The adapter cannot create
host processes or execute native binaries.
Unsupported commands fail explicitly.

## Fresh JavaScript Execution

`wasm-rquickjs:execution` runs asynchronous JavaScript jobs in fresh QuickJS runtimes for both
TypeScript and Scala actors. Use `startJavaScript` for live output and cancellation, or
`runJavaScript` for collected output. Entry files ending in `.ts`, `.mts`, or `.cts` are
transformed at runtime, and inline TypeScript is accepted with `language: 'typescript'`. The same
transformation applies to `import()` and `require()` of TypeScript files and to
`stripTypeScriptTypes` from `node:module`. The transformation transpiles syntax but does not
type-check or read `tsconfig.json`. Scala actors use the typed `golem.host.JavaScriptExecution`
facade: `run` and `start` take `Options(Code.Source(source, Language.TypeScript))` or
`Options(Code.Entry(path))` with optional `cwd`, `argv`, `env`, `timeoutMs`, `maxBytes`, and
`overflow`.

Each job receives an explicit environment allowlist and fresh globals, process state, timers, and
module caches. Jobs still share the component filesystem and host capabilities, so this is not a
security sandbox. Always provide a positive timeout for untrusted or potentially CPU-bound code.

## Module-Level `await`

Module code, the top-level statements of a module, can `await` host work, such as `const config = await (await fetch(url)).json()`. The component preset decides when that code runs:

- **`optimized` preset (the default):** the `preinitializeJs` build step runs the module code during `golem build`, and the component keeps the result in its snapshot. Only outgoing HTTP (`fetch`) works at this point; any other host import fails the build with "this import is not available during pre-initialization". The whole module initialization must finish within 30 seconds. A failed request fails the build, and the deployed component stays as it was.
- **`quick` preset:** the module code runs when an actor starts, in the actor's first async export, and the actor's other invocations wait until it finishes. The oplog records the requests, so an actor that recovers after a crash replays the recorded responses and does not send the requests again.

### Refreshing data fetched at build time

An up-to-date build skips `preinitializeJs`, so the snapshot keeps the responses of the last build that ran the step. Deploying or starting an actor does not run the module code again. To fetch the data again, change a source file of the component or run `golem build --force-build --yes`.

### Deploying a `quick` build

`golem deploy` discovers the actor types through a synchronous export, which cannot wait for host work. When module code awaits host work every time the module is evaluated, discovery of a `quick` build fails with "Module initialization is pending in a synchronous export", and it sends no request. Deploy with the `optimized` preset instead, or move the host work into the actor's `init` or into a method.

## Dynamic `import()`

In TypeScript and Effect components, a module that the application loads with a literal `import("...")` evaluates on its first `import()`, not when the component starts. Later imports return the same namespace. When the module throws, the `import()` rejects, so an optional dependency can be handled with `catch`:

```typescript
const native = await import("optional-native-package").catch(() => undefined);
```

- With the `optimized` preset, `golem build` evaluates the modules that module-level code imports and stores the result in the snapshot. A module that only a method imports evaluates at its first use, once in each actor.
- The bundler must see the module name. It cannot bundle `import(name)` with a name computed at runtime.
- The bundler can place modules that several imports share in one file. These modules evaluate together, so do not depend on the order of side effects between separately imported modules.

Applications whose `rollup.config.component.mjs` sets `inlineDynamicImports: true` do not get this behavior: all modules evaluate at load, and an `import()` during top-level `await` can return `undefined`. Remove that setting and set `lazyModules` in the build steps of `golem.yaml`; see the `golem-edit-manifest` skill.

## File I/O

Use `node:fs` or `node:fs/promises` for filesystem operations. This is the standard way to read/write files in both TypeScript and Scala actors.

### TypeScript

```typescript
import * as fs from 'node:fs';

// Synchronous
const content = fs.readFileSync('/data/config.json', 'utf-8');

// Async
import * as fsp from 'node:fs/promises';
const data = await fsp.readFile('/data/config.json', 'utf-8');
```

### Scala (via Scala.js interop)

```scala
import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport

@js.native
@JSImport("node:fs", JSImport.Namespace)
private object Fs extends js.Object {
  def readFileSync(path: String, encoding: String): String = js.native
  def writeFileSync(path: String, data: String): Unit = js.native
  def existsSync(path: String): Boolean = js.native
}

// Usage
val content = Fs.readFileSync("/data/config.json", "utf-8")
```

> **Important (Scala.js):** WASI modules like `node:fs` are **not** available during the build-time pre-initialization (wizer) phase — they are only available at runtime. If you import `node:fs` at the top level of a Scala.js module, the import executes during pre-initialization and will fail. Use **lazy initialization** (`lazy val`) or defer the import to method bodies to ensure the module is loaded at runtime:
>
> ```scala
> // ✅ CORRECT — lazy val defers initialization to first use at runtime
> private lazy val fs: Fs.type = Fs
>
> // ❌ WRONG — top-level val triggers import during pre-initialization
> private val fs: Fs.type = Fs
> ```

## Reference

Check the [wasm-rquickjs README](https://github.com/golemcloud/wasm-rquickjs) for the most up-to-date list of available APIs.

### Looking up Golem SDK signatures

The full TypeScript type definitions for the Golem SDK live at:

```
node_modules/@golemcloud/golem-ts-sdk/dist/index.d.mts
```

Grep there (and in the `dist/host/` and `dist/lib/` subdirectories under the same package) when
you need the exact signature of a helper such as `durable`,
`withRetryPolicy`, `Duration`, `Predicate`, `Policy`, `NamedPolicy`, etc. The shipped
`dist/index.mjs` is a single-line minified bundle and is **not** a useful reference; always read
the `.d.mts` instead.
