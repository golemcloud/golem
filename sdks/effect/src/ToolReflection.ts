/** Effect-native reflection for ambient Golem tools. @since 1.6.0 */
import type * as Common from "golem:tool/common@0.1.0"
import type * as Core from "golem:core/types@2.0.0"
import { Effect, Result, Scope, Stream } from "effect"
import {
  collectToolInvocation,
  createToolClientRuntime,
  isRpcError,
  type CollectedToolInvocation,
  type ToolRuntimeError,
} from "./BridgeTool.js"
import { ToolClient } from "./host/ToolClient.js"
import { toolInvocation } from "./internal/tool/invocation.js"
import { ToolResultDecoder } from "./internal/tool/resultDecoder.js"
import type { Invocation, InvocationId } from "./InvocationId.js"
import { mapInvocation } from "./internal/rpc.js"
import { parseUuid } from "golem:core/types@2.0.0"
import { agentIdToWit } from "./internal/agentId.js"
import {
  decodedToolFailure,
  discardRejectedPayload,
} from "./internal/tool/discardRejectedPayload.js"
import { wholeToolCall } from "./internal/tool/resultObserver.js"
import {
  cloneSchemaValue,
  field,
  schemaValueEquals,
  schemaShapesMatch,
  t,
  v,
  type SchemaGraph,
  type SchemaType,
  type SchemaValue,
} from "./internal/schema-model/model.js"
import {
  schemaGraphRootsFromWit,
  schemaGraphFromWit,
  schemaGraphToWit,
  schemaValueFromWit,
  schemaValueToWit,
} from "./internal/schema-model/wit.js"
import { freezeSchemaGraph, SchemaRef, type JsonValue } from "./SchemaRef.js"
import { SchemaRenderError } from "./internal/reflection/schemaRender.js"
import { attachJsonFieldDefaults } from "./internal/reflection/jsonFieldDefaults.js"

const EMPTY_TUPLE_GRAPH: SchemaGraph = { defs: new Map(), root: t.tuple([]) }

/** Values that canonical JSON input supplies for omitted scalar options, fixed positionals, and flags. */
const omittedJsonDefaults = new WeakMap<ToolArgument, SchemaValue>()

/** A local schema, metadata, or remote output failure. @since 1.6.0 @category errors */
export class ToolReflectionError {
  readonly _tag = "ToolReflectionError"
  constructor(
    readonly phase: "discovery" | "schema" | "input" | "invoke" | "output",
    readonly cause: unknown,
  ) {}

  /** A readable description of the failure cause. @since 1.6.0 */
  get message(): string {
    const cause = this.cause
    return cause instanceof Error || cause instanceof ToolReflectionError
      ? cause.message
      : String(cause)
  }
}

/** One declared argument in the effective command input. @since 1.6.0 @category models */
export interface ToolArgument {
  readonly name: string
  readonly aliases: ReadonlyArray<string>
  readonly kind: "positional" | "tail" | "option" | "flag"
  readonly required: boolean
  readonly schema: SchemaRef
  readonly optionalCarrier?: true
  readonly default?: SchemaValue
  readonly defaultJson?: JsonValue
  readonly envVar?: string
}

/** A declared custom tool failure decoded from the discovered schema. @since 1.6.0 @category errors */
export interface ReflectedToolFailure {
  readonly name: string
  readonly value?: JsonValue
}

/** A scoped command invocation with independent outputs and structured result. @since 1.6.0 @category streams */
export interface StartedToolInvocation<A, E = never> {
  readonly stdout?: Stream.Stream<Uint8Array, ToolRuntimeError<never>>
  readonly stderr?: Stream.Stream<Uint8Array, ToolRuntimeError<never>>
  readonly result: Effect.Effect<A, ToolRuntimeError<E> | ToolReflectionError>
  readonly cancel: Effect.Effect<void>
  /** Stop result delivery without cancelling the invocation or outputs. */
  readonly detach: Effect.Effect<void>
  readonly collect: Effect.Effect<
    CollectedToolInvocation<A, ToolRuntimeError<E> | ToolReflectionError, ToolRuntimeError<never>>
  >
}

const resultFromCollected = <A, ResultError, OutputError>(
  collected: CollectedToolInvocation<A, ResultError, OutputError>,
  payload: (value: A) => Common.TypedSchemaValue | undefined,
): Effect.Effect<A, ResultError | OutputError> => {
  if (Result.isFailure(collected.result)) return Effect.fail(collected.result.failure)
  if (Result.isFailure(collected.stdout))
    return discardRejectedPayload(
      payload(collected.result.success),
      Effect.fail(collected.stdout.failure),
    )
  if (Result.isFailure(collected.stderr))
    return discardRejectedPayload(
      payload(collected.result.success),
      Effect.fail(collected.stderr.failure),
    )
  return Effect.succeed(collected.result.success)
}

/** A callable command in a discovered tool snapshot. @since 1.6.0 @category models */
export class ToolCommand {
  readonly name: string
  readonly path: ReadonlyArray<string>
  readonly aliases: ReadonlyArray<string>
  readonly doc: Common.Doc
  readonly promptHint?: string
  readonly children: ReadonlyArray<ToolCommand>
  readonly arguments: ReadonlyArray<ToolArgument>
  readonly constraints: ReadonlyArray<Common.Constraint>
  readonly inputSchema?: SchemaRef
  readonly stdin?: Common.StreamSpec
  readonly stdout?: Common.StreamSpec
  readonly stderr?: Common.StreamSpec
  readonly result?: SchemaRef
  readonly errors: ReadonlyArray<{ readonly name: string; readonly payload?: SchemaRef }>
  readonly annotations?: Common.CommandAnnotations
  private readonly wireGraph?: SchemaGraph
  private readonly resultDecoder = new ToolResultDecoder(
    () => this.result && schemaGraphToWit(this.result.graph),
  )

  /** Registered function name. @since 1.6.0 @category models */
  get functionName() {
    return this.toolName
  }

  constructor(
    readonly toolName: string,
    node: Common.CommandNode,
    path: ReadonlyArray<string>,
    inherited: ReadonlyArray<ToolArgument>,
    graph: SchemaGraph,
    typeAt: (index: number) => SchemaType,
    children: ReadonlyArray<ToolCommand>,
  ) {
    this.name = node.name
    this.path = Object.freeze([...path])
    this.aliases = Object.freeze([...node.aliases])
    this.doc = node.doc
    this.children = Object.freeze([...children])
    const globals = [
      ...node.globals.options.map((option) => optionArgument(option, graph, typeAt)),
      ...node.globals.flags.map((flag) => flagArgument(flag, graph)),
    ]
    const body = node.body
    this.promptHint = body?.promptHint
    const local: ToolArgument[] = body
      ? [
          ...body.positionals.fixed.map((positional) => {
            const optional = !positional.required && positional.default_ === undefined
            const schema = SchemaRef.fromImmutableGraph(
              graph,
              optional ? optionalRoot(graph, typeAt(positional.type)) : typeAt(positional.type),
            )
            const defaultValue =
              positional.default_ === undefined
                ? undefined
                : schemaValueFromWit(positional.default_)
            const argument: ToolArgument = Object.freeze({
              kind: "positional" as const,
              name: positional.name,
              aliases: [] as ReadonlyArray<string>,
              required: positional.required,
              optionalCarrier: optional ? (true as const) : undefined,
              get default() {
                return defaultValue === undefined ? undefined : cloneSchemaValue(defaultValue)
              },
              defaultJson:
                defaultValue === undefined ? undefined : canonicalDefault(schema, defaultValue),
              schema,
            })
            if (defaultValue !== undefined) omittedJsonDefaults.set(argument, defaultValue)
            return argument
          }),
          ...(body.positionals.tail
            ? [
                Object.freeze({
                  kind: "tail" as const,
                  name: body.positionals.tail.name,
                  aliases: [] as ReadonlyArray<string>,
                  required: body.positionals.tail.min > 0,
                  default: body.positionals.tail.min > 0 ? undefined : v.list([]),
                  defaultJson: body.positionals.tail.min > 0 ? undefined : freezeJson([]),
                  schema: SchemaRef.fromImmutableGraph(
                    graph,
                    t.list(typeAt(body.positionals.tail.itemType)),
                  ),
                }),
              ]
            : []),
          ...body.options.map((option) => optionArgument(option, graph, typeAt)),
          ...body.flags.map((flag) => flagArgument(flag, graph)),
        ]
      : []
    const localNames = new Set(local.flatMap((argument) => [argument.name, ...argument.aliases]))
    this.arguments = Object.freeze(
      [...inherited, ...globals]
        .filter(
          (argument) => ![argument.name, ...argument.aliases].some((name) => localNames.has(name)),
        )
        .concat(local),
    )
    this.constraints = Object.freeze([...(body?.constraints ?? [])])
    this.stdin = body?.stdin
    this.stdout = body?.stdout
    this.stderr = body?.stderr
    this.annotations = body?.annotations
    this.result = body?.result
      ? SchemaRef.fromImmutableGraph(graph, typeAt(body.result.type))
      : undefined
    this.errors = Object.freeze(
      (body?.errors ?? []).map((error) =>
        Object.freeze({
          name: error.name,
          payload:
            error.payload === undefined
              ? undefined
              : SchemaRef.fromImmutableGraph(graph, typeAt(error.payload)),
        }),
      ),
    )
    if (body) {
      this.inputSchema = SchemaRef.fromImmutableGraph(
        graph,
        t.record(this.arguments.map((argument) => field(argument.name, argument.schema.root))),
      )
      attachJsonFieldDefaults(
        this.inputSchema,
        new Map(
          this.arguments.flatMap((argument) => {
            const value = omittedJsonDefaults.get(argument)
            return value === undefined ? [] : [[argument.name, value] as const]
          }),
        ),
      )
      this.wireGraph = this.inputSchema.graph
    }
    Object.freeze(this)
  }

  /** Pack canonical JSON before a remote call. @since 1.6.0 @category validation */
  packJson(input: JsonValue): Core.SchemaValueTree {
    if (!this.inputSchema) throw new ToolReflectionError("input", "command has no body")
    const validated = this.inputSchema.validateJson(input)
    if (!validated.success) {
      const issue = validated.issues[0]
      throw new ToolReflectionError(
        "input",
        issue?.cause ?? new SchemaRenderError(issue?.path ?? [], issue?.message ?? "invalid input"),
      )
    }
    const value = validated.value
    this.validateConstraints(value)
    return value
  }

  /** Validate canonical JSON without dispatching. @since 1.6.0 @category validation */
  validateJson(input: JsonValue): ReturnType<SchemaRef["validateJson"]> {
    try {
      return { success: true, value: this.packJson(input) }
    } catch (error) {
      const cause = error instanceof ToolReflectionError ? error.cause : error
      return {
        success: false,
        issues: [
          {
            path: cause instanceof SchemaRenderError ? cause.path : [],
            message: cause instanceof Error ? cause.message : String(cause),
            phase: error instanceof ToolReflectionError ? error.phase : "input",
            cause,
          },
        ],
      }
    }
  }

  private validateConstraints(value: Core.SchemaValueTree): void {
    const model = schemaValueFromWit(value)
    if (model.tag !== "record")
      throw new ToolReflectionError("input", "tool input must be a record")
    const values = new Map(
      this.arguments.map((argument, index) => [argument.name, model.fields[index]]),
    )
    const matches = (reference: Common.Ref): boolean => {
      const name = reference.tag === "present" ? reference.val : reference.val.name
      const argument = this.arguments.find(
        (candidate) => candidate.name === name || candidate.aliases.includes(name),
      )
      if (!argument)
        throw new ToolReflectionError("schema", `unknown constraint argument '${name}'`)
      const actual = values.get(argument.name)!
      return reference.tag === "present"
        ? valuePresent(actual, argument.default, argument.kind === "flag")
        : valueMatches(actual, schemaValueFromWit(reference.val.value))
    }
    const quantify = (refs: ReadonlyArray<Common.Ref>, quantifier: Common.Quantifier) =>
      quantifier === "all" ? refs.every(matches) : refs.some(matches)
    this.constraints.forEach((constraint, index) => {
      const satisfied = (() => {
        switch (constraint.tag) {
          case "requires-all":
            return quantify(constraint.val, "all")
          case "requires-any":
            return quantify(constraint.val, "any")
          case "all-or-none": {
            const count = constraint.val.filter(matches).length
            return count === 0 || count === constraint.val.length
          }
          case "mutex-groups":
            return constraint.val.filter((group) => quantify(group.refs, "all")).length <= 1
          case "implies":
            return (
              !quantify(constraint.val.lhs, constraint.val.lhsQuant) ||
              quantify(constraint.val.rhs, constraint.val.rhsQuant)
            )
          case "forbids":
            return (
              !quantify(constraint.val.lhs, constraint.val.lhsQuant) ||
              !quantify(constraint.val.rhs, "any")
            )
        }
      })()
      if (!satisfied)
        throw new ToolReflectionError("input", `tool command constraint ${index} is not satisfied`)
    })
  }

  /** Start a scoped schema-native call. @since 1.6.0 @category invocation */
  startValue(
    input: Core.SchemaValueTree,
    stdin?: Stream.Stream<Uint8Array>,
  ): Effect.Effect<
    StartedToolInvocation<Core.SchemaValueTree | undefined, ReflectedToolFailure>,
    ToolReflectionError | ToolRuntimeError<ReflectedToolFailure>,
    ToolClient | Scope.Scope
  > {
    const command = {
      inputSchema: this.inputSchema,
      wireGraph: this.wireGraph,
      stdin: this.stdin,
      stdout: this.stdout,
      stderr: this.stderr,
      result: this.result,
      toolName: this.toolName,
      path: this.path,
      validateConstraints: (value: Core.SchemaValueTree) => this.validateConstraints(value),
      mapFailure: (error: ToolRuntimeError<never>) => this.mapFailure(error),
    }
    return Effect.gen(function* () {
      if (!command.inputSchema || !command.wireGraph)
        return yield* Effect.fail(new ToolReflectionError("input", "command has no body"))
      if (!command.inputSchema.validateValue(input).success)
        return yield* Effect.fail(new ToolReflectionError("input", "invalid tool input"))
      yield* Effect.try({
        try: () => command.validateConstraints(input),
        catch: (cause) => new ToolReflectionError("input", cause),
      })
      if (command.stdin?.required && !stdin)
        return yield* Effect.fail(new ToolReflectionError("input", "command requires stdin"))
      const runtime = createToolClientRuntime(command.toolName, true)
      const started = yield* runtime.start<never>(
        command.path,
        { graph: command.wireGraph, value: schemaValueFromWit(input) },
        stdin,
        command.stdout !== undefined,
        command.stderr !== undefined,
      )
      const stdout = started.stdout
      const stderr = started.stderr
      const result = started.result.pipe(
        Effect.catch((error) => {
          const mapped = command.mapFailure(error)
          const payload =
            error.tag === "rpc" &&
            error.error.tag === "remote-tool-error" &&
            error.error.val.tag === "custom-error"
              ? error.error.val.val.payload
              : undefined
          return discardRejectedPayload(
            mapped instanceof ToolReflectionError ? payload : undefined,
            Effect.fail(mapped),
          )
        }),
        Effect.flatMap((terminal) => {
          return discardRejectedPayload(
            terminal.result,
            Effect.suspend(() => {
              if (!command.result) {
                return terminal.result === undefined
                  ? Effect.succeed(undefined)
                  : Effect.fail(new ToolReflectionError("output", "unexpected remote result"))
              }
              if (!terminal.result)
                return Effect.fail(
                  new ToolReflectionError("output", "missing or malformed remote result"),
                )
              return Effect.try({
                try: () =>
                  schemaShapesMatch(
                    command.result!.graph,
                    schemaGraphFromWit(terminal.result!.graph),
                  ) && command.result!.validateValue(terminal.result!.value).success,
                catch: (cause) => new ToolReflectionError("output", cause),
              }).pipe(
                Effect.flatMap((valid) =>
                  valid
                    ? Effect.succeed(terminal.result!.value)
                    : Effect.fail(new ToolReflectionError("output", "malformed remote result")),
                ),
              )
            }),
          )
        }),
      )
      const collect = collectToolInvocation(result, stdout, stderr)
      return { stdout, stderr, result, cancel: started.cancel, detach: started.detach, collect }
    })
  }

  /** Start a scoped canonical JSON call. @since 1.6.0 @category invocation */
  startJson(
    input: JsonValue,
    stdin?: Stream.Stream<Uint8Array>,
  ): Effect.Effect<
    StartedToolInvocation<JsonValue | undefined, ReflectedToolFailure>,
    ToolReflectionError | ToolRuntimeError<ReflectedToolFailure>,
    ToolClient | Scope.Scope
  > {
    return Effect.try({
      try: () => this.packJson(input),
      catch: (cause) => new ToolReflectionError("input", cause),
    }).pipe(
      Effect.flatMap((value) => this.startValue(value, stdin)),
      Effect.map((started) => {
        const result = started.result.pipe(
          Effect.flatMap((value) =>
            value === undefined
              ? Effect.succeed(undefined)
              : discardRejectedPayload(
                  { graph: schemaGraphToWit(this.result!.graph), value },
                  Effect.try({
                    try: () => this.result!.unpackJson(value),
                    catch: (cause) => new ToolReflectionError("output", cause),
                  }),
                ),
          ),
        )
        const collect = collectToolInvocation(result, started.stdout, started.stderr)
        return {
          stdout: started.stdout,
          stderr: started.stderr,
          result,
          cancel: started.cancel,
          detach: started.detach,
          collect,
        }
      }),
    )
  }

  /** Await a schema-native result, draining optional stdout concurrently. @since 1.6.0 @category invocation */
  invokeValue(input: Core.SchemaValueTree, stdin?: Stream.Stream<Uint8Array>) {
    if (this.stdout?.required || this.stderr?.required)
      return Effect.fail(
        new ToolReflectionError("input", "command requires caller-readable output"),
      )
    return Effect.scoped(
      wholeToolCall(this.startValue(input, stdin), (started) => started.collect).pipe(
        Effect.flatMap((collected) =>
          resultFromCollected(collected, (value) =>
            value === undefined
              ? undefined
              : { graph: schemaGraphToWit(this.result!.graph), value },
          ),
        ),
      ),
    )
  }

  /** Await a canonical JSON result. @since 1.6.0 @category invocation */
  invokeJson(input: JsonValue, stdin?: Stream.Stream<Uint8Array>) {
    return Effect.try({
      try: () => this.packJson(input),
      catch: (cause) => new ToolReflectionError("input", cause),
    }).pipe(
      Effect.flatMap((value) => this.invokeValue(value, stdin)),
      Effect.flatMap((value) =>
        value === undefined
          ? Effect.succeed(undefined)
          : discardRejectedPayload(
              { graph: schemaGraphToWit(this.result!.graph), value },
              Effect.try({
                try: () => this.result!.unpackJson(value),
                catch: (cause) => new ToolReflectionError("output", cause),
              }),
            ),
      ),
    )
  }

  /** Accept work and retain its structured result. @since 1.6.0 @category invocation */
  triggerValue(input: Core.SchemaValueTree, stdin?: Stream.Stream<Uint8Array>) {
    return this.acceptValue(input, stdin)
  }

  /** Schedule structured input without stdin. @since 1.6.0 @category invocation */
  scheduleValue(at: import("golem:tool/host@0.1.0").Datetime, input: Core.SchemaValueTree) {
    return this.acceptValue(input, undefined, at)
  }

  private acceptValue(
    input: Core.SchemaValueTree,
    stdin?: Stream.Stream<Uint8Array>,
    at?: import("golem:tool/host@0.1.0").Datetime,
  ) {
    const command = {
      inputSchema: this.inputSchema,
      wireGraph: this.wireGraph,
      stdin: this.stdin,
      stdout: this.stdout,
      stderr: this.stderr,
      toolName: this.toolName,
      path: this.path,
      wrap: (raw: import("golem:agent/host@2.0.0").Invocation) => this.wrapInvocation(raw),
      validateConstraints: (value: Core.SchemaValueTree) => this.validateConstraints(value),
    }
    return Effect.gen(function* () {
      if (!at && command.stdin?.required && !stdin)
        return yield* Effect.fail(new ToolReflectionError("input", "command requires stdin"))
      if (
        !command.inputSchema ||
        !command.wireGraph ||
        !command.inputSchema.validateValue(input).success
      )
        return yield* Effect.fail(new ToolReflectionError("input", "invalid tool input"))
      yield* Effect.try({
        try: () => command.validateConstraints(input),
        catch: (cause) => new ToolReflectionError("input", cause),
      })
      const host = yield* ToolClient
      const rpc = yield* Effect.try({
        try: () => host.createRpc(command.toolName),
        catch: (cause) =>
          isRpcError(cause)
            ? ({ tag: "rpc", error: cause } as ToolRuntimeError<never>)
            : new ToolReflectionError("invoke", cause),
      })
      const source = stdin
        ? yield* Stream.toAsyncIterableEffect(
            Stream.mapEffect(stdin, (value) =>
              value.byteLength > 0
                ? Effect.succeed({ tag: "ok" as const, val: value })
                : Effect.fail(new ToolReflectionError("input", "stdin yielded an empty chunk")),
            ),
          )
        : undefined
      const raw = yield* Effect.tryPromise({
        try: () => {
          const wireInput = {
            graph: schemaGraphToWit(command.wireGraph!),
            value: input,
          }
          return at
            ? rpc.schedule(at, [...command.path], wireInput)
            : rpc.trigger(
                [...command.path],
                wireInput,
                source ? host.createStdinFromStream(source) : undefined,
              )
        },
        catch: (cause) =>
          isRpcError(cause)
            ? ({ tag: "rpc", error: cause } as ToolRuntimeError<never>)
            : new ToolReflectionError("invoke", cause),
      })
      return yield* command.wrap(raw)
    })
  }

  /** Admit canonical JSON work without observing its result. @since 1.6.0 @category invocation */
  triggerJson(input: JsonValue, stdin?: Stream.Stream<Uint8Array>) {
    return Effect.try({
      try: () => this.packJson(input),
      catch: (cause) => new ToolReflectionError("input", cause),
    }).pipe(
      Effect.flatMap((value) => this.triggerValue(value, stdin)),
      Effect.map((handle) => this.jsonInvocation(handle)),
    )
  }

  /** Schedule canonical JSON input. @since 1.6.0 @category invocation */
  scheduleJson(at: import("golem:tool/host@0.1.0").Datetime, input: JsonValue) {
    return Effect.try({
      try: () => this.packJson(input),
      catch: (cause) => new ToolReflectionError("input", cause),
    }).pipe(
      Effect.flatMap((value) => this.scheduleValue(at, value)),
      Effect.map((handle) => this.jsonInvocation(handle)),
    )
  }

  private jsonInvocation<E>(handle: Invocation<Core.SchemaValueTree | undefined, E>) {
    return mapInvocation(handle, (value) =>
      value === undefined
        ? Effect.succeed(undefined)
        : discardRejectedPayload(
            { graph: schemaGraphToWit(this.result!.graph), value },
            Effect.try({
              try: () => this.result!.unpackJson(value),
              catch: (cause) => new ToolReflectionError("output", cause),
            }),
          ),
    )
  }

  /** Rebuild a command-specific observer. @since 1.6.0 @category invocation */
  getInvocation(id: InvocationId) {
    const wrap = (raw: import("golem:agent/host@2.0.0").Invocation) => this.wrapInvocation(raw)
    return Effect.gen(function* () {
      const host = yield* ToolClient
      const raw = yield* Effect.try({
        try: () =>
          host.getInvocation!({
            owner:
              id.toolName === undefined
                ? { tag: "agent", val: agentIdToWit(id.agentId) }
                : { tag: "tool", val: id.toolName },
            id: parseUuid(id.uuid),
          }),
        catch: (cause) => new ToolReflectionError("invoke", cause),
      })
      return yield* wrap(raw)
    })
  }

  private wrapInvocation(raw: import("golem:agent/host@2.0.0").Invocation) {
    return toolInvocation(Effect.succeed(raw), this.resultDecoder, (terminal) => {
      if (terminal.tag === "err")
        return Effect.fail(this.mapFailure({ tag: "rpc", error: terminal.val }))
      const payload = terminal.val
      return discardRejectedPayload(
        payload,
        Effect.try({
          try: () => {
            if (!this.result) {
              if (payload) throw new Error("unexpected remote result")
              return undefined
            }
            if (
              !payload ||
              !schemaShapesMatch(this.result.graph, schemaGraphFromWit(payload.graph)) ||
              !this.result.validateValue(payload.value).success
            )
              throw new Error("missing or malformed remote result")
            return payload.value
          },
          catch: (cause) => new ToolReflectionError("output", cause),
        }),
      )
    })
  }

  private mapFailure(
    error: ToolRuntimeError<never>,
  ): ToolRuntimeError<ReflectedToolFailure> | ToolReflectionError {
    if (
      error.tag !== "rpc" ||
      error.error.tag !== "remote-tool-error" ||
      error.error.val.tag !== "custom-error"
    )
      return error
    const custom = error.error.val.val
    const declared = this.errors.find((entry) => entry.name === custom.name)
    if (!declared) return decodedToolFailure(error)
    try {
      if (!declared.payload) {
        if (
          !schemaShapesMatch(EMPTY_TUPLE_GRAPH, schemaGraphFromWit(custom.payload.graph)) ||
          !new SchemaRef(schemaGraphToWit(EMPTY_TUPLE_GRAPH)).validateValue(custom.payload.value)
            .success
        )
          return new ToolReflectionError("output", "custom error has an unexpected payload")
        return decodedToolFailure({ tag: "tool", error: { name: custom.name } })
      }
      if (
        !schemaShapesMatch(declared.payload.graph, schemaGraphFromWit(custom.payload.graph)) ||
        !declared.payload.validateValue(custom.payload.value).success
      )
        return new ToolReflectionError("output", "custom error payload is malformed")
      return decodedToolFailure({
        tag: "tool",
        error: {
          name: custom.name,
          value: declared.payload.unpackJson(custom.payload.value),
        },
      })
    } catch (cause) {
      return new ToolReflectionError("output", cause)
    }
  }
}

/** Strict callable command lookup for one reflected tool. @since 1.6.0 @category models */
export interface ReflectedToolClient {
  readonly command: (path: ReadonlyArray<string>) => ToolCommand
}

/** An immutable runtime-discovered tool registration. @since 1.6.0 @category models */
export class ToolType {
  readonly name: string
  readonly lookupName: string
  readonly version: string
  readonly implementedBy: Core.ComponentId
  readonly commands: ReadonlyArray<ToolCommand>
  readonly client: ReflectedToolClient

  constructor(registered: import("golem:tool/host@0.1.0").RegisteredTool) {
    const snapshot = immutableSnapshot(registered)
    const raw = snapshot.definition
    if (raw.commands.nodes.length === 0) throw new TypeError("tool has no root command")
    this.name = raw.commands.nodes[0].name
    this.lookupName = registered.lookupName
    this.version = raw.version
    this.implementedBy = registered.implementedBy
    const decoded = schemaGraphRootsFromWit(
      raw.schema,
      raw.schema.typeNodes.map((_, i) => i),
    )
    const graph = freezeSchemaGraph({ defs: decoded.defs, root: decoded.roots[raw.schema.root] })
    const typeAt = (index: number) => {
      const selected = decoded.roots[index]
      if (!selected) throw new TypeError(`tool schema node ${index} is missing`)
      return selected
    }
    const seen = new Set<number>()
    const build = (
      index: number,
      path: ReadonlyArray<string>,
      inherited: ReadonlyArray<ToolArgument>,
    ): ToolCommand => {
      if (seen.has(index)) throw new TypeError("tool command tree has a cycle or shared child")
      const node = raw.commands.nodes[index]
      if (!node) throw new TypeError(`tool command node ${index} is missing`)
      seen.add(index)
      const globals = [
        ...node.globals.options.map((option) => optionArgument(option, graph, typeAt)),
        ...node.globals.flags.map((flag) => flagArgument(flag, graph)),
      ]
      const children = node.subcommands.map((child) =>
        build(child, [...path, raw.commands.nodes[child]?.name ?? ""], [...inherited, ...globals]),
      )
      return new ToolCommand(this.lookupName, node, path, inherited, graph, typeAt, children)
    }
    this.commands = Object.freeze([build(0, [], [])])
    if (seen.size !== raw.commands.nodes.length)
      throw new TypeError("tool has unreachable commands")
    this.client = Object.freeze({
      command: (path: ReadonlyArray<string>) => {
        const command = this.command(path)
        if (!command?.inputSchema)
          throw new TypeError(`unknown callable command '${path.join(" ")}'`)
        return command
      },
    })
    Object.freeze(this)
  }

  /** Resolve names and aliases to a canonical command. @since 1.6.0 @category lookup */
  command(path: ReadonlyArray<string>): ToolCommand | undefined {
    let current = this.commands[0]
    for (const segment of path) {
      current = current.children.find(
        (child) => child.name === segment || child.aliases.includes(segment),
      )!
      if (!current) return undefined
    }
    return current
  }
}

const immutableSnapshot = <T>(value: T): T => {
  if (Array.isArray(value)) return Object.freeze(value.map(immutableSnapshot)) as T
  if (value instanceof Uint8Array) return value.slice() as T
  if (value !== null && typeof value === "object") {
    const copy = Object.fromEntries(
      Object.entries(value).map(([key, child]) => [key, immutableSnapshot(child)]),
    )
    return Object.freeze(copy) as T
  }
  return value
}

/** A fully dynamic client bound only to an ambient tool name. @since 1.6.0 @category models */
export class DynamicToolClient {
  constructor(readonly name: string) {}

  /** Start a scoped call with a caller-owned packed value. @since 1.6.0 @category invocation */
  start(
    path: ReadonlyArray<string>,
    input: Core.TypedSchemaValue,
    stdin?: Stream.Stream<Uint8Array>,
    withStdout = false,
    withStderr = false,
  ): Effect.Effect<
    StartedToolInvocation<Core.TypedSchemaValue | undefined>,
    ToolReflectionError | ToolRuntimeError<never>,
    ToolClient | Scope.Scope
  > {
    const name = this.name
    return Effect.gen(function* () {
      const encoded = yield* Effect.try({
        try: () => ({
          graph: schemaGraphFromWit(input.graph),
          value: schemaValueFromWit(input.value),
        }),
        catch: (cause) => new ToolReflectionError("input", cause),
      })
      const started = yield* createToolClientRuntime(name, true).start<never>(
        path,
        encoded,
        stdin,
        withStdout,
        withStderr,
      )
      const stdout = started.stdout
      const stderr = started.stderr
      const result = started.result.pipe(Effect.map((terminal) => terminal.result))
      const collect = collectToolInvocation(result, stdout, stderr)
      return { stdout, stderr, result, cancel: started.cancel, detach: started.detach, collect }
    })
  }

  /** Await a packed result and drain stdout. @since 1.6.0 @category invocation */
  invoke(
    path: ReadonlyArray<string>,
    input: Core.TypedSchemaValue,
    stdin?: Stream.Stream<Uint8Array>,
  ) {
    return Effect.scoped(
      wholeToolCall(this.start(path, input, stdin), (started) => started.collect).pipe(
        Effect.flatMap((collected) => resultFromCollected(collected, (value) => value)),
      ),
    )
  }

  /** Admit a caller-owned packed value without observing its result. @since 1.6.0 @category invocation */
  trigger(
    path: ReadonlyArray<string>,
    input: Core.TypedSchemaValue,
    stdin?: Stream.Stream<Uint8Array>,
  ) {
    return this.accept(path, input, stdin)
  }

  /** Schedule a caller-owned structured value. @since 1.6.0 @category invocation */
  schedule(
    at: import("golem:tool/host@0.1.0").Datetime,
    path: ReadonlyArray<string>,
    input: Core.TypedSchemaValue,
  ) {
    return this.accept(path, input, undefined, at)
  }

  private accept(
    path: ReadonlyArray<string>,
    input: Core.TypedSchemaValue,
    stdin?: Stream.Stream<Uint8Array>,
    at?: import("golem:tool/host@0.1.0").Datetime,
  ) {
    const name = this.name
    return Effect.gen(function* () {
      const host = yield* ToolClient
      const rpc = yield* Effect.try({
        try: () => host.createRpc(name),
        catch: (cause) =>
          isRpcError(cause)
            ? ({ tag: "rpc", error: cause } as ToolRuntimeError<never>)
            : new ToolReflectionError("invoke", cause),
      })
      const source = stdin
        ? yield* Stream.toAsyncIterableEffect(
            Stream.map(stdin, (value) => ({ tag: "ok" as const, val: value })),
          )
        : undefined
      return yield* toolInvocation(
        Effect.tryPromise({
          try: () =>
            at
              ? rpc.schedule(at, [...path], input)
              : rpc.trigger(
                  [...path],
                  input,
                  source ? host.createStdinFromStream(source) : undefined,
                ),
          catch: (cause) =>
            isRpcError(cause)
              ? ({ tag: "rpc", error: cause } as ToolRuntimeError<never>)
              : new ToolReflectionError("invoke", cause),
        }),
        undefined,
        (terminal) =>
          terminal.tag === "ok"
            ? Effect.succeed(terminal.val)
            : Effect.fail({ tag: "rpc" as const, error: terminal.val }),
      )
    })
  }

  /** Rebuild a packed result observer. @since 1.6.0 @category invocation */
  getInvocation(id: InvocationId) {
    return Effect.gen(function* () {
      const host = yield* ToolClient
      return yield* toolInvocation(
        Effect.try({
          try: () =>
            host.getInvocation!({
              owner:
                id.toolName === undefined
                  ? { tag: "agent", val: agentIdToWit(id.agentId) }
                  : { tag: "tool", val: id.toolName },
              id: parseUuid(id.uuid),
            }),
          catch: (cause) => new ToolReflectionError("invoke", cause),
        }),
        undefined,
        (terminal) =>
          terminal.tag === "ok"
            ? Effect.succeed(terminal.val)
            : Effect.fail({ tag: "rpc" as const, error: terminal.val }),
      )
    })
  }
}

/** Enumerate accessible native tool types. @since 1.6.0 @category discovery */
export const getAllToolTypes = (): Effect.Effect<
  ReadonlyArray<ToolType>,
  ToolReflectionError,
  ToolClient
> =>
  Effect.gen(function* () {
    const host = yield* ToolClient
    return yield* Effect.tryPromise({
      try: async () => (await host.getAllTools()).map((registered) => new ToolType(registered)),
      catch: (cause) => new ToolReflectionError("discovery", cause),
    })
  })

/** Look up one accessible native tool type. @since 1.6.0 @category discovery */
export const getToolType = (
  name: string,
): Effect.Effect<ToolType | undefined, ToolReflectionError, ToolClient> =>
  Effect.gen(function* () {
    const host = yield* ToolClient
    return yield* Effect.tryPromise({
      try: async () => {
        const registered = await host.getTool(name)
        return registered ? new ToolType(registered) : undefined
      },
      catch: (cause) => new ToolReflectionError("discovery", cause),
    })
  })

function optionArgument(
  option: Common.OptionSpec,
  graph: SchemaGraph,
  typeAt: (index: number) => SchemaType,
): ToolArgument {
  const root =
    option.shape.tag === "repeatable-list"
      ? t.list(typeAt(option.shape.val.itemType))
      : option.shape.tag === "repeatable-map"
        ? typeAt(option.shape.val.mapType)
        : typeAt(option.shape.val)
  const optional =
    !option.required &&
    option.default_ === undefined &&
    option.shape.tag !== "repeatable-list" &&
    option.shape.tag !== "repeatable-map"
  const schema = SchemaRef.fromImmutableGraph(graph, optional ? optionalRoot(graph, root) : root)
  const defaultValue =
    option.default_ !== undefined
      ? schemaValueFromWit(option.default_)
      : !option.required && option.shape.tag === "repeatable-list"
        ? v.list([])
        : !option.required && option.shape.tag === "repeatable-map"
          ? v.map([])
          : undefined
  const argument: ToolArgument = Object.freeze({
    kind: "option",
    name: option.long,
    aliases: Object.freeze([...option.aliases]),
    required: option.required,
    optionalCarrier: optional ? true : undefined,
    get default() {
      return defaultValue === undefined ? undefined : cloneSchemaValue(defaultValue)
    },
    defaultJson: defaultValue === undefined ? undefined : canonicalDefault(schema, defaultValue),
    envVar: option.envVar,
    schema,
  })
  if (
    option.default_ !== undefined &&
    (option.shape.tag === "scalar" || option.shape.tag === "optional-scalar")
  )
    omittedJsonDefaults.set(argument, defaultValue!)
  return argument
}

function optionalRoot(graph: SchemaGraph, root: SchemaType): SchemaType {
  let current = root
  const seen = new Set<string>()
  while (current.body.tag === "ref") {
    if (seen.has(current.body.id))
      throw new TypeError(`Cyclic tool schema ref '${current.body.id}'`)
    seen.add(current.body.id)
    const definition = graph.defs.get(current.body.id)
    if (!definition) throw new TypeError(`Unresolved tool schema ref '${current.body.id}'`)
    current = definition.body
  }
  return current.body.tag === "option" ? root : t.option(root)
}

function flagArgument(flag: Common.FlagSpec, graph: SchemaGraph): ToolArgument {
  const defaultValue = flag.shape.tag === "bool-flag" ? v.bool(flag.shape.val.default_) : v.u32(0)
  const schema = SchemaRef.fromImmutableGraph(
    graph,
    flag.shape.tag === "bool-flag" ? t.bool() : t.u32(),
  )
  const argument: ToolArgument = Object.freeze({
    kind: "flag",
    name: flag.long,
    aliases: Object.freeze([...flag.aliases]),
    required: false,
    default: defaultValue,
    defaultJson: freezeJson(schema.unpackJson(schemaValueToWit(defaultValue))),
    envVar: flag.envVar,
    schema,
  })
  omittedJsonDefaults.set(argument, defaultValue)
  return argument
}

function valuePresent(value: SchemaValue, defaultValue?: SchemaValue, flag = false): boolean {
  if (flag) return defaultValue !== undefined && !schemaValueEquals(value, defaultValue)
  if (defaultValue !== undefined && schemaValueEquals(value, defaultValue)) return false
  switch (value.tag) {
    case "option":
      return value.value !== undefined
    case "list":
    case "fixed-list":
      return value.elements.length > 0
    case "map":
      return value.entries.length > 0
    case "bool":
      return value.value
    case "u32":
      return value.value !== 0
    default:
      return true
  }
}

function valueMatches(value: SchemaValue, expected: SchemaValue): boolean {
  if (schemaValueEquals(value, expected)) return true
  switch (value.tag) {
    case "option":
      return value.value !== undefined && valueMatches(value.value, expected)
    case "list":
    case "fixed-list":
      return value.elements.some((item) => valueMatches(item, expected))
    case "map":
      return value.entries.some((entry) => valueMatches(entry.value, expected))
    default:
      return false
  }
}

function freezeJson<T extends JsonValue>(value: T): T {
  if (typeof value === "object" && value !== null) {
    for (const child of Object.values(value)) freezeJson(child)
    Object.freeze(value)
  }
  return value
}

function canonicalDefault(schema: SchemaRef, value: SchemaValue): JsonValue | undefined {
  try {
    return freezeJson(schema.unpackJson(schemaValueToWit(value)))
  } catch {
    return undefined
  }
}
/** Reflected function models and discovery. @since 1.6.0 @category models */
export {
  ToolReflectionError as FunctionReflectionError,
  type ToolArgument as FunctionArgument,
  type ReflectedToolFailure as ReflectedFunctionFailure,
  type StartedToolInvocation as StartedFunctionInvocation,
  ToolCommand as FunctionCommand,
  ReflectedToolClient as ReflectedFunctionClient,
  ToolType as FunctionType,
  DynamicToolClient as DynamicFunctionClient,
  getAllToolTypes as getAllFunctionTypes,
  getToolType as getFunctionType,
} from "./ToolReflection.js"
