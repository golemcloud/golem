// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import type {
  ToolHttpMount,
  CommandAnnotations,
  Doc,
  DuplicateKeyPolicy,
  Formatter,
  InvocationResult as WireInvocationResult,
  Quantifier,
  Repetition,
  StreamSpec,
  Tool as WireTool,
  ToolError as WireToolError,
  TypedSchemaValue as WireTypedSchemaValue,
} from 'golem:tool/common@0.1.0';
import type { ByteStreamItem, ToolOutputWriter } from 'golem:tool/streams@0.1.0';
import { Invocation } from './bridge/agent';
import type { InvocationId } from './invocationId';
import type { ReadOnlyOption } from './method';
import {
  compileToolHttp,
  compileToolMount,
  type HttpEndpointSpec,
  type HttpMountSpec,
  type HttpPrefixSpec,
} from './http';
import type {
  SchemaValueStream,
  SchemaValueTree as WireSchemaValueTree,
} from 'golem:core/types@2.0.0';
import { unwrapSchemaValueStream } from './internal/schema-model/schemaValueStreamHandle';
import {
  deferredStartedToolInvocation,
  isDecodedToolError,
  mapSettledToolResult,
  resultFromSettledToolResult,
  startedToolInvocation,
  type SettledToolResult,
  type StartedToolInvocation,
  type ToolInputStream,
} from './internal/tool/startedToolInvocation';
import type { Caller } from './caller';
import { assertNotLiveValue, type RejectLiveValues } from './liveValues';
import {
  type ExtendedCommandBody,
  type ExtendedCommandNode,
  type ExtendedConstraint,
  type ExtendedErrorCase,
  type ExtendedGlobals,
  type ExtendedOptionShape,
  type ExtendedOptionSpec,
  type ExtendedRef,
  type ExtendedResultSpec,
  type ExtendedToolRuntime,
  type SubtreeForward,
  type ToolHelpArgument,
  type ToolHelpProjection,
  ExtendedToolType,
  codecValue,
  emptyDoc,
  emptyGlobals,
  emptyPositionals,
  graftSubtree,
  listCodec,
  normalizeExtendedTool,
  parseSourceValue,
  schemaErrorCode,
  schemaValueConforms,
  toolBuildError,
  validateToolIdentifier,
} from './internal/tool';
import {
  preflightWitTypedSchemaValue,
  preflightWitValueTree,
  schemaGraphFromWit,
  schemaGraphsEquivalent,
  schemaValueFromWit,
  t,
  type SchemaValue,
  type TypedSchemaValue,
} from './internal/schema-model';
import { ToolRegistry } from './internal/registry/toolRegistry';
import {
  detachGuestPermissionCardResource,
  restoreGuestPermissionCardHandleFromWire,
} from './internal/schema-model/permissionCardHandle';
import { PERMISSION_CARD_INTERNAL } from './internal/schema-model/permissionCardInternal';
import type { ToolClientOptions } from './toolClient';
import {
  emptyMiddlewareParameterCodec,
  ToolMiddlewareRegistry,
} from './internal/registry/toolMiddlewareRegistry';
import { closeAsyncIterable, isAsyncIterable } from './internal/tool/asyncIterable';
import { compileSchema, SchemaCompilationError } from './schema/adapter';
import {
  directSchemaValueFromWit,
  relinquishSchemaValueCapabilities,
  type SchemaCodec,
} from './schema/codec';
import type { StandardSchemaV1 } from './schema/standardSchema';

export type { ToolInputStream } from './internal/tool/startedToolInvocation';

export type CamelCase<Name extends string> = Name extends `${infer Head}-${infer Tail}`
  ? `${Head}${Capitalize<CamelCase<Tail>>}`
  : Name;

type Simplify<Value> = { [Key in keyof Value]: Value[Key] } & {};
type SchemaOutput<Schema extends StandardSchemaV1> = StandardSchemaV1.InferOutput<Schema>;
type SuccessOutput<Schema extends StandardSchemaV1> = [SchemaOutput<Schema>] extends [void]
  ? undefined
  : SchemaOutput<Schema>;
type StreamPresence = 'none' | 'optional' | 'required';
declare const TAIL_ARGUMENT: unique symbol;
declare const GLOBAL_SURFACES: unique symbol;
declare const BODY_SURFACES: unique symbol;

type AddArgument<Args, Name extends string, Value, Required extends boolean> = Args &
  (Required extends true
    ? { [Key in CamelCase<Name>]: Value }
    : { [Key in CamelCase<Name>]?: Value });
interface ArgumentSurface<Name extends string = string, Aliases extends string = string> {
  readonly name: Name;
  readonly aliases: Aliases;
}
type GlobalEntries<Globals> = Globals extends {
  readonly [GLOBAL_SURFACES]: infer Entries;
}
  ? Entries
  : never;
type GlobalArguments<Globals> = Omit<Globals, typeof GLOBAL_SURFACES>;
type OptionAliases<Options> = Options extends { readonly aliases: readonly (infer Alias)[] }
  ? Extract<Alias, string>
  : never;
type AddGlobalArgument<
  Globals,
  Name extends string,
  Value,
  Required extends boolean,
  Options,
> = AddArgument<GlobalArguments<Globals>, Name, Value, Required> & {
  readonly [GLOBAL_SURFACES]:
    | GlobalEntries<Globals>
    | ArgumentSurface<Name, OptionAliases<Options>>;
};
type SurfaceIdentifiers<Entry> =
  Entry extends ArgumentSurface<infer Name, infer Aliases> ? Name | Aliases : never;
type CapturedGlobalNames<ChildGlobals, InheritedGlobals> =
  GlobalEntries<ChildGlobals> extends infer Entry
    ? Entry extends ArgumentSurface<infer Name, string>
      ? Extract<
          SurfaceIdentifiers<Entry>,
          SurfaceIdentifiers<GlobalEntries<InheritedGlobals>>
        > extends never
        ? never
        : CamelCase<Name>
      : never
    : never;
type UncapturedGlobalEntries<ChildGlobals, InheritedGlobals> =
  GlobalEntries<ChildGlobals> extends infer Entry
    ? Entry extends ArgumentSurface
      ? Extract<
          SurfaceIdentifiers<Entry>,
          SurfaceIdentifiers<GlobalEntries<InheritedGlobals>>
        > extends never
        ? Entry
        : never
      : never
    : never;
type ReconcileGlobalArguments<ChildGlobals, InheritedGlobals> = Omit<
  GlobalArguments<ChildGlobals>,
  CapturedGlobalNames<ChildGlobals, InheritedGlobals>
> & {
  readonly [GLOBAL_SURFACES]: UncapturedGlobalEntries<ChildGlobals, InheritedGlobals>;
};
type MergeGlobalArguments<InheritedGlobals, LocalGlobals> = GlobalArguments<InheritedGlobals> &
  GlobalArguments<LocalGlobals> & {
    readonly [GLOBAL_SURFACES]: GlobalEntries<InheritedGlobals> | GlobalEntries<LocalGlobals>;
  };
type BodySurfaceEntries<Args> = Args extends {
  readonly [BODY_SURFACES]: infer Entries;
}
  ? Entries
  : never;
type BodyArguments<Args> = Omit<Args, typeof BODY_SURFACES>;
type AddBodyArgument<
  Args,
  Name extends string,
  Value,
  Required extends boolean,
  Aliases extends string = never,
> = AddArgument<BodyArguments<Args>, Name, Value, Required> & {
  readonly [BODY_SURFACES]: BodySurfaceEntries<Args> | ArgumentSurface<Name, Aliases>;
};
type CapturedBodyNames<Args, InheritedGlobals> =
  BodySurfaceEntries<Args> extends infer Entry
    ? Entry extends ArgumentSurface<infer Name, string>
      ? Extract<
          SurfaceIdentifiers<Entry>,
          SurfaceIdentifiers<GlobalEntries<InheritedGlobals>>
        > extends never
        ? never
        : CamelCase<Name>
      : never
    : never;
type UncapturedBodyEntries<Args, InheritedGlobals> =
  BodySurfaceEntries<Args> extends infer Entry
    ? Entry extends ArgumentSurface
      ? Extract<
          SurfaceIdentifiers<Entry>,
          SurfaceIdentifiers<GlobalEntries<InheritedGlobals>>
        > extends never
        ? Entry
        : never
      : never
    : never;
type ReconcileBodyArguments<Args, InheritedGlobals> = Omit<
  Args,
  CapturedBodyNames<Args, InheritedGlobals> | typeof BODY_SURFACES
> & {
  readonly [BODY_SURFACES]: UncapturedBodyEntries<Args, InheritedGlobals>;
};
type TailArgumentKey<Args> = Args extends { readonly [TAIL_ARGUMENT]: infer Key }
  ? Extract<Key, PropertyKey>
  : never;
type NonTailBodyEntries<Args> =
  BodySurfaceEntries<Args> extends infer Entry
    ? Entry extends ArgumentSurface<infer Name, string>
      ? CamelCase<Name> extends TailArgumentKey<Args>
        ? never
        : Entry
      : never
    : never;
type ReplaceTailArgument<Args, Name extends string, Value> = Omit<
  Args,
  TailArgumentKey<Args> | typeof TAIL_ARGUMENT | typeof BODY_SURFACES
> & { [Key in CamelCase<Name>]: Value } & {
  readonly [TAIL_ARGUMENT]: CamelCase<Name>;
  readonly [BODY_SURFACES]: NonTailBodyEntries<Args> | ArgumentSurface<Name, never>;
};
type PublicArguments<Args> = Omit<Args, typeof TAIL_ARGUMENT | typeof BODY_SURFACES>;

type HasDefault<Options> = Options extends { readonly default: unknown } ? true : false;
type IsRequired<Options, Default extends boolean> = Options extends {
  readonly required: infer Required;
}
  ? Required extends true
    ? true
    : Required extends false
      ? false
      : Default
  : Default;
type IsRepeatable<Options> = Options extends { readonly repeatable: RepeatableMode } ? true : false;
type OptionIsRequired<Options> =
  IsRepeatable<Options> extends true
    ? true
    : HasDefault<Options> extends true
      ? true
      : IsRequired<Options, false>;
type PositionalIsRequired<Options> =
  HasDefault<Options> extends true ? true : IsRequired<Options, true>;
type FlagValue<Options> = Options extends { readonly kind: 'count-flag' } ? number : boolean;
type SchemaProducesMap<Schema extends StandardSchemaV1> =
  SchemaOutput<Schema> extends ReadonlyMap<unknown, unknown>
    ? true
    : Schema extends { readonly keyType: unknown; readonly valueType: unknown }
      ? true
      : false;
type OptionValue<Schema extends StandardSchemaV1, Options> =
  IsRepeatable<Options> extends true
    ? SchemaProducesMap<Schema> extends true
      ? SchemaOutput<Schema>
      : SchemaOutput<Schema>[]
    : Options extends { readonly optionalScalar: true }
      ? HasDefault<Options> extends true
        ? SchemaOutput<Schema>
        : SchemaOutput<Schema> | undefined
      : SchemaOutput<Schema>;
type StreamState<Options> = Options extends { readonly required: true } ? 'required' : 'optional';

export interface ToolBodyModel<
  Args = {},
  Success = undefined,
  Errors = never,
  Stdin extends StreamPresence = 'none',
  Stdout extends StreamPresence = 'none',
  Stderr extends StreamPresence = 'none',
> {
  readonly args: Args;
  readonly success: Success;
  readonly errors: Errors;
  readonly stdin: Stdin;
  readonly stdout: Stdout;
  readonly stderr: Stderr;
}

type AnyToolBodyModel = ToolBodyModel<any, any, any, any, any, any>;

export interface ToolCommandModel<
  Name extends string = string,
  Globals = {},
  Body extends AnyToolBodyModel | undefined = AnyToolBodyModel | undefined,
  Children = {},
> {
  readonly name: Name;
  readonly globals: Globals;
  readonly body: Body;
  readonly children: Children;
}

export interface ToolSubtreeModel<Command = ToolCommandModel> {
  readonly ownership: 'subtree';
  readonly command: Command;
}

type BodyModelOf<Builder> =
  Builder extends BodyBuilder<
    infer Args,
    infer Success,
    infer Errors,
    infer Stdin,
    infer Stdout,
    infer Stderr
  >
    ? ToolBodyModel<Args, Success, Errors, Stdin, Stdout, Stderr>
    : never;

export type ToolCommandModelOf<Builder> =
  Builder extends CommandBuilder<infer Name, infer Globals, infer Body, infer Children, boolean>
    ? ToolCommandModel<Name, Globals, Body, Children>
    : never;

type BodyArgs<Body> =
  Body extends ToolBodyModel<infer Args, unknown, unknown, any, any, any>
    ? PublicArguments<Args>
    : {};
type BodySuccess<Body> =
  Body extends ToolBodyModel<unknown, infer Success, unknown, any, any, any> ? Success : never;
type BodyErrors<Body> =
  Body extends ToolBodyModel<unknown, unknown, infer Errors, any, any, any> ? Errors : never;
type BodyStdin<Body> =
  Body extends ToolBodyModel<unknown, unknown, unknown, infer Stdin, any, any> ? Stdin : 'none';
type BodyStdout<Body> =
  Body extends ToolBodyModel<unknown, unknown, unknown, any, infer Stdout, any> ? Stdout : 'none';
type BodyStderr<Body> =
  Body extends ToolBodyModel<unknown, unknown, unknown, any, any, infer Stderr> ? Stderr : 'none';
type ReconcileBodyModel<Body, InheritedGlobals> =
  Body extends ToolBodyModel<
    infer Args,
    infer Success,
    infer Errors,
    infer Stdin,
    infer Stdout,
    infer Stderr
  >
    ? ToolBodyModel<
        ReconcileBodyArguments<Args, InheritedGlobals>,
        Success,
        Errors,
        Stdin,
        Stdout,
        Stderr
      >
    : Body;

type StreamContextField<
  Name extends string,
  Presence extends StreamPresence,
  Stream,
> = Presence extends 'required'
  ? { readonly [Key in Name]: Stream }
  : Presence extends 'optional'
    ? { readonly [Key in Name]?: Stream }
    : {};

export type ToolInvocationContext<
  Stdin extends StreamPresence = StreamPresence,
  Stdout extends StreamPresence = StreamPresence,
  Stderr extends StreamPresence = StreamPresence,
> = Simplify<
  { readonly caller: Caller; readonly signal: AbortSignal } & StreamContextField<
    'stdin',
    Stdin,
    ReadableStream<Uint8Array>
  > &
    StreamContextField<'stdout', Stdout, WritableStream<Uint8Array>> &
    StreamContextField<'stderr', Stderr, WritableStream<Uint8Array>>
>;

export interface ToolOk<Value> {
  readonly tag: 'ok';
  readonly value: Value;
}

export type ToolErr<Name extends string, Payload = never> = [Payload] extends [never]
  ? {
      readonly tag: 'err';
      readonly name: Name;
      readonly hasPayload: false;
      readonly payload?: never;
    }
  : {
      readonly tag: 'err';
      readonly name: Name;
      readonly hasPayload: true;
      readonly payload: Payload;
    };

export type ToolResult<Success, Errors = never> = ToolOk<Success> | Errors;

export function ok<Value>(value: Value): ToolOk<Value> {
  return { tag: 'ok', value };
}

export function err<const Name extends string>(name: Name): ToolErr<Name>;
export function err<const Name extends string, Payload>(
  name: Name,
  payload: Payload,
): ToolErr<Name, Payload>;
export function err(name: string, payload?: unknown): ToolErr<string, unknown> | ToolErr<string> {
  return arguments.length === 1
    ? { tag: 'err', name, hasPayload: false }
    : { tag: 'err', name, hasPayload: true, payload };
}

export type ToolHandler<Args, Success, Errors, Context> = (
  args: Simplify<Args>,
  context: Context,
) => ToolResult<Success, Errors> | Promise<ToolResult<Success, Errors>>;

const COMMAND_IMPLEMENTATION = Symbol('golem.tool.commandImplementation');

export type NestedCommandImplementation<Body, Children> = Children & {
  readonly [COMMAND_IMPLEMENTATION]: { readonly body: Body; readonly receiver: Children };
};

export function command<const Children extends object>(
  children: Children,
): NestedCommandImplementation<undefined, Children>;
export function command<Body, const Children extends object>(
  body: Body,
  children: Children,
): NestedCommandImplementation<Body, Children>;
export function command<Body, Children extends object>(
  bodyOrChildren: Body | Children,
  maybeChildren?: Children,
): NestedCommandImplementation<Body | undefined, Children> {
  const body = maybeChildren === undefined ? undefined : (bodyOrChildren as Body);
  const children = (maybeChildren === undefined ? bodyOrChildren : maybeChildren) as Children;
  const result = Object.create(
    Object.getPrototypeOf(children),
    Object.getOwnPropertyDescriptors(children),
  ) as NestedCommandImplementation<Body | undefined, Children>;
  Object.defineProperty(result, COMMAND_IMPLEMENTATION, {
    value: { body, receiver: children },
    enumerable: false,
  });
  return result;
}

type HandlerFor<Model, Inherited> =
  Model extends ToolCommandModel<string, infer Globals, infer Body, object>
    ? Body extends AnyToolBodyModel
      ? ToolHandler<
          GlobalArguments<MergeGlobalArguments<Inherited, Globals>> & BodyArgs<Body>,
          BodySuccess<Body>,
          BodyErrors<Body>,
          ToolInvocationContext<BodyStdin<Body>, BodyStdout<Body>, BodyStderr<Body>>
        >
      : never
    : never;

type ChildImplementations<Children, Inherited> = {
  [Name in keyof Children as Children[Name] extends ToolSubtreeModel
    ? never
    : Name]: NodeImplementation<Children[Name], Inherited>;
} & {
  [Name in keyof Children as Children[Name] extends ToolSubtreeModel ? Name : never]?: never;
};

type NodeImplementation<Model, Inherited> =
  Model extends ToolCommandModel<string, infer Globals, infer Body, infer Children>
    ? keyof Children extends never
      ? Body extends AnyToolBodyModel
        ? HandlerFor<Model, Inherited>
        : NestedCommandImplementation<undefined, {}>
      : Body extends AnyToolBodyModel
        ? NestedCommandImplementation<
            HandlerFor<Model, Inherited>,
            ChildImplementations<Children, MergeGlobalArguments<Inherited, Globals>>
          >
        : NestedCommandImplementation<
            undefined,
            ChildImplementations<Children, MergeGlobalArguments<Inherited, Globals>>
          >
    : never;

type RootImplementation<Model> =
  Model extends ToolCommandModel<infer Name, infer Globals, infer Body, infer Children>
    ? Simplify<
        (Body extends AnyToolBodyModel ? { [Key in Name]: HandlerFor<Model, {}> } : {}) &
          ChildImplementations<Children, Globals>
      >
    : never;

export type ToolImplementation<Definition> = RootImplementation<ToolCommandModelOf<Definition>>;

declare const TOOL_CLIENT_ERRORS: unique symbol;

export interface ToolClientMethod<Args, Result, Errors = never> {
  (args: Simplify<Args>): Result;
  trigger(
    args: Simplify<Args>,
  ): Promise<
    Invocation<
      Result extends Promise<infer T>
        ? T
        : Result extends StartedToolInvocation<infer T>
          ? T
          : never
    >
  >;
  schedule(
    at: import('golem:tool/host@0.1.0').Datetime,
    args: Simplify<Omit<Args, 'stdin'>>,
  ): Promise<
    Invocation<
      Result extends Promise<infer T>
        ? T
        : Result extends StartedToolInvocation<infer T>
          ? T
          : never
    >
  >;
  getInvocation(
    id: InvocationId,
  ): Invocation<
    Result extends Promise<infer T> ? T : Result extends StartedToolInvocation<infer T> ? T : never
  >;
  readonly [TOOL_CLIENT_ERRORS]: Errors;
}

export type ToolClientErrors<Method> = Method extends {
  readonly [TOOL_CLIENT_ERRORS]: infer Errors;
}
  ? Errors
  : never;

type ClientStdin<Body> = StreamContextField<'stdin', BodyStdin<Body>, ToolInputStream>;

type ClientResult<Body> =
  BodyStdout<Body> extends 'required' | 'optional'
    ? StartedToolInvocation<BodySuccess<Body>>
    : BodyStderr<Body> extends 'required' | 'optional'
      ? StartedToolInvocation<BodySuccess<Body>>
      : [BodySuccess<Body>] extends [undefined]
        ? Promise<void>
        : Promise<BodySuccess<Body>>;

type ClientMethodFor<Model, Inherited> =
  Model extends ToolCommandModel<string, infer Globals, infer Body, object>
    ? Body extends AnyToolBodyModel
      ? ToolClientMethod<
          GlobalArguments<MergeGlobalArguments<Inherited, Globals>> &
            BodyArgs<Body> &
            ClientStdin<Body>,
          ClientResult<Body>,
          BodyErrors<Body>
        >
      : never
    : never;

type ChildClients<Children, Inherited> = {
  [Name in keyof Children]: NodeClient<Children[Name], Inherited>;
};

type NodeClient<Model, Inherited, Reconcile extends boolean = false> =
  Model extends ToolSubtreeModel<infer Command>
    ? NodeClient<Command, Inherited, true>
    : Model extends ToolCommandModel<string, infer Globals, infer Body, infer Children>
      ? NodeClientWithGlobals<
          Model,
          Inherited,
          Reconcile extends true ? ReconcileGlobalArguments<Globals, Inherited> : Globals,
          Reconcile extends true ? ReconcileBodyModel<Body, Inherited> : Body,
          Children
        >
      : never;

type NodeClientWithGlobals<Model, Inherited, Globals, Body, Children> =
  Model extends ToolCommandModel<infer Name, unknown, AnyToolBodyModel | undefined, object>
    ? Body extends AnyToolBodyModel
      ? ClientMethodFor<ToolCommandModel<Name, Globals, Body, Children>, Inherited> &
          ChildClients<Children, MergeGlobalArguments<Inherited, Globals>>
      : ChildClients<Children, MergeGlobalArguments<Inherited, Globals>>
    : never;

type RootClient<Model> =
  Model extends ToolCommandModel<infer Name, infer Globals, infer Body, infer Children>
    ? (Body extends AnyToolBodyModel ? { [Key in Name]: ClientMethodFor<Model, {}> } : {}) &
        ChildClients<Children, Globals>
    : never;

export type ToolClient<Definition> = Simplify<RootClient<ToolCommandModelOf<Definition>>>;

type UnderlyingStdin<Body> = StreamContextField<'stdin', BodyStdin<Body>, AsyncIterable<number>>;

export type ToolUnderlyingInvocation<Result> = {
  readonly result: Promise<Result>;
  cancel(): void;
};

type UnderlyingInvocation<Body> = ToolUnderlyingInvocation<BodySuccess<Body>> &
  (BodyStdout<Body> extends 'required'
    ? { readonly stdout: AsyncIterable<number> }
    : BodyStdout<Body> extends 'optional'
      ? { readonly stdout?: AsyncIterable<number> }
      : { readonly stdout?: never }) &
  (BodyStderr<Body> extends 'required'
    ? { readonly stderr: AsyncIterable<number> }
    : BodyStderr<Body> extends 'optional'
      ? { readonly stderr?: AsyncIterable<number> }
      : { readonly stderr?: never });

type UnderlyingOutputField<Name extends 'stdout' | 'stderr', Presence> = Presence extends 'required'
  ? { readonly [Key in Name]: AsyncIterable<number> }
  : Presence extends 'optional'
    ? { readonly [Key in Name]?: AsyncIterable<number> }
    : {};

type UnderlyingResult<Body> =
  BodyStderr<Body> extends 'required' | 'optional'
    ? ([BodySuccess<Body>] extends [undefined] ? {} : { result: BodySuccess<Body> }) &
        UnderlyingOutputField<'stdout', BodyStdout<Body>> &
        UnderlyingOutputField<'stderr', BodyStderr<Body>>
    : BodyStdout<Body> extends 'required'
      ? [BodySuccess<Body>] extends [undefined]
        ? AsyncIterable<number>
        : { result: BodySuccess<Body>; stdout: AsyncIterable<number> }
      : BodyStdout<Body> extends 'optional'
        ? [BodySuccess<Body>] extends [undefined]
          ? AsyncIterable<number> | undefined
          : { result: BodySuccess<Body>; stdout?: AsyncIterable<number> }
        : [BodySuccess<Body>] extends [undefined]
          ? void
          : BodySuccess<Body>;

export type ToolUnderlyingMethod<Args, Body, Errors = never> = {
  start(args: Simplify<Args>): Promise<UnderlyingInvocation<Body>>;
  readonly [TOOL_CLIENT_ERRORS]: Errors;
} & (BodyStdout<Body> extends 'none'
  ? BodyStderr<Body> extends 'none'
    ? (args: Simplify<Args>) => Promise<UnderlyingResult<Body>>
    : {}
  : {});

type UnderlyingMethodFor<Model, Inherited> =
  Model extends ToolCommandModel<string, infer Globals, infer Body, object>
    ? Body extends AnyToolBodyModel
      ? ToolUnderlyingMethod<
          GlobalArguments<MergeGlobalArguments<Inherited, Globals>> &
            BodyArgs<Body> &
            UnderlyingStdin<Body>,
          Body,
          BodyErrors<Body>
        >
      : never
    : never;

type UnderlyingChildClients<Children, Inherited> = {
  [Name in keyof Children]: UnderlyingNodeClient<Children[Name], Inherited>;
};

type UnderlyingNodeClient<Model, Inherited, Reconcile extends boolean = false> =
  Model extends ToolSubtreeModel<infer Command>
    ? UnderlyingNodeClient<Command, Inherited, true>
    : Model extends ToolCommandModel<string, infer Globals, infer Body, infer Children>
      ? UnderlyingNodeClientWithGlobals<
          Model,
          Inherited,
          Reconcile extends true ? ReconcileGlobalArguments<Globals, Inherited> : Globals,
          Reconcile extends true ? ReconcileBodyModel<Body, Inherited> : Body,
          Children
        >
      : never;

type UnderlyingNodeClientWithGlobals<Model, Inherited, Globals, Body, Children> =
  Model extends ToolCommandModel<infer Name, unknown, AnyToolBodyModel | undefined, object>
    ? Body extends AnyToolBodyModel
      ? UnderlyingMethodFor<ToolCommandModel<Name, Globals, Body, Children>, Inherited> &
          UnderlyingChildClients<Children, MergeGlobalArguments<Inherited, Globals>>
      : UnderlyingChildClients<Children, MergeGlobalArguments<Inherited, Globals>>
    : never;

type RootUnderlyingClient<Model> =
  Model extends ToolCommandModel<infer Name, infer Globals, infer Body, infer Children>
    ? (Body extends AnyToolBodyModel ? { [Key in Name]: UnderlyingMethodFor<Model, {}> } : {}) &
        UnderlyingChildClients<Children, Globals>
    : never;

export type ToolUnderlying<Definition> = Simplify<
  RootUnderlyingClient<ToolCommandModelOf<Definition>>
>;
export type ToolUnderlyingErrors<Method> = ToolClientErrors<Method>;

export type ToolMiddlewareInvocationContext<
  UnderlyingDefinition,
  Stdin extends StreamPresence = StreamPresence,
  Parameters = {},
> = Simplify<
  {
    readonly caller: Caller;
    /** Aborts when a cancel request of the middleware call reaches the guest code. */
    readonly signal: AbortSignal;
    readonly underlying: ToolUnderlying<UnderlyingDefinition>;
    readonly parameters: Parameters;
  } & StreamContextField<'stdin', Stdin, AsyncIterable<number>>
>;

export type ToolMiddlewareHandler<Args, Result, Context> = (
  args: Simplify<Args>,
  context: Context,
) => Result | Promise<Result>;

type MiddlewareHandlerFor<Model, Inherited, UnderlyingDefinition, Params> =
  Model extends ToolCommandModel<string, infer Globals, infer Body, object>
    ? Body extends AnyToolBodyModel
      ? ToolMiddlewareHandler<
          GlobalArguments<MergeGlobalArguments<Inherited, Globals>> & BodyArgs<Body>,
          UnderlyingResult<Body>,
          ToolMiddlewareInvocationContext<UnderlyingDefinition, BodyStdin<Body>, Params>
        >
      : never
    : never;

type MiddlewareChildImplementations<Children, Inherited, UnderlyingDefinition, Params> = {
  [Name in keyof Children]: MiddlewareNodeImplementation<
    Children[Name],
    Inherited,
    UnderlyingDefinition,
    Params
  >;
};

type MiddlewareNodeImplementation<
  Model,
  Inherited,
  UnderlyingDefinition,
  Params,
  Reconcile extends boolean = false,
> =
  Model extends ToolSubtreeModel<infer Command>
    ? MiddlewareNodeImplementation<Command, Inherited, UnderlyingDefinition, Params, true>
    : Model extends ToolCommandModel<string, infer Globals, infer Body, infer Children>
      ? MiddlewareNodeImplementationWithGlobals<
          Model,
          Inherited,
          UnderlyingDefinition,
          Reconcile extends true ? ReconcileGlobalArguments<Globals, Inherited> : Globals,
          Reconcile extends true ? ReconcileBodyModel<Body, Inherited> : Body,
          Children,
          Params
        >
      : never;

type MiddlewareNodeImplementationWithGlobals<
  Model,
  Inherited,
  UnderlyingDefinition,
  Globals,
  Body,
  Children,
  Params,
> =
  Model extends ToolCommandModel<infer Name, unknown, AnyToolBodyModel | undefined, object>
    ? keyof Children extends never
      ? Body extends AnyToolBodyModel
        ? MiddlewareHandlerFor<
            ToolCommandModel<Name, Globals, Body, Children>,
            Inherited,
            UnderlyingDefinition,
            Params
          >
        : NestedCommandImplementation<undefined, {}>
      : Body extends AnyToolBodyModel
        ? NestedCommandImplementation<
            MiddlewareHandlerFor<
              ToolCommandModel<Name, Globals, Body, Children>,
              Inherited,
              UnderlyingDefinition,
              Params
            >,
            MiddlewareChildImplementations<
              Children,
              MergeGlobalArguments<Inherited, Globals>,
              UnderlyingDefinition,
              Params
            >
          >
        : NestedCommandImplementation<
            undefined,
            MiddlewareChildImplementations<
              Children,
              MergeGlobalArguments<Inherited, Globals>,
              UnderlyingDefinition,
              Params
            >
          >
    : never;

type RootMiddlewareImplementation<Model, UnderlyingDefinition, Parameters> =
  Model extends ToolCommandModel<infer Name, infer Globals, infer Body, infer Children>
    ? Simplify<
        (Body extends AnyToolBodyModel
          ? {
              [Key in Name]: MiddlewareHandlerFor<Model, {}, UnderlyingDefinition, Parameters>;
            }
          : {}) &
          MiddlewareChildImplementations<Children, Globals, UnderlyingDefinition, Parameters>
      >
    : never;

export type ToolMiddlewareImplementation<
  PresentedDefinition,
  ExpectedDefinition = PresentedDefinition,
  Parameters = {},
> = RootMiddlewareImplementation<
  ToolCommandModelOf<PresentedDefinition>,
  ExpectedDefinition,
  Parameters
>;

export interface ImplementedToolMiddleware<Name extends string = string> {
  readonly name: Name;
}

/**
 * Behavioral hints of a command. `readOnly` is `true` or an object with a
 * `cache` time-to-live: Golem may reuse a successful result of the same call
 * for `ttlNanos` nanoseconds.
 */
export interface CommandAnnotationsOptions {
  readonly readOnly?:
    | boolean
    | { readonly cache?: Extract<ReadOnlyOption['cache'], { ttlNanos: bigint }> };
  readonly destructive?: boolean;
  readonly idempotent?: boolean;
  readonly openWorld?: boolean;
}

interface ToolMiddlewareMetadataOptions<Name extends string> {
  readonly name: Name;
  readonly version?: string;
  readonly aliases?: readonly string[];
  readonly doc?: DocInput;
  readonly parameterSchema?: StandardSchemaV1;
  /** Whether a reused tool result may skip this middleware. Defaults to `false`. */
  readonly skipOnCacheHit?: boolean;
}

export type ToolMiddlewareOptions<
  Name extends string,
  PresentedDefinition,
  ExpectedDefinition = PresentedDefinition,
  ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
> =
  | TransparentToolMiddlewareOptions<Name, PresentedDefinition, ParameterSchema>
  | AdapterToolMiddlewareOptions<Name, PresentedDefinition, ExpectedDefinition, ParameterSchema>;

type TransparentToolMiddlewareOptions<
  Name extends string,
  Definition,
  ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
> = ToolMiddlewareMetadataOptions<Name> & {
  readonly parameterSchema?: ParameterSchema;
  readonly wraps?: undefined;
  readonly implementation: ToolMiddlewareImplementation<
    Definition,
    Definition,
    SchemaOutput<ParameterSchema>
  >;
};

type AdapterToolMiddlewareOptions<
  Name extends string,
  PresentedDefinition,
  ExpectedDefinition,
  ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
> = ToolMiddlewareMetadataOptions<Name> & {
  readonly parameterSchema?: ParameterSchema;
  readonly wraps: ExpectedDefinition;
  readonly implementation: ToolMiddlewareImplementation<
    PresentedDefinition,
    ExpectedDefinition,
    SchemaOutput<ParameterSchema>
  >;
};

export interface UniversalToolUnderlying {
  readonly invoke: UniversalToolUnderlyingInvoke;
  invokeAndAwait(
    commandPath: readonly string[],
    input: WireTypedSchemaValue,
    stdin: AsyncIterable<number> | undefined,
  ): Promise<WireInvocationResult>;
}

export interface UniversalToolUnderlyingInvoke {
  (
    commandPath: readonly string[],
    input: WireTypedSchemaValue,
    stdin: AsyncIterable<number> | undefined,
  ): Promise<
    ToolUnderlyingInvocation<WireInvocationResult> & {
      readonly stdout?: AsyncIterable<number>;
      readonly stderr?: AsyncIterable<number>;
    }
  >;
  readonly [TOOL_CLIENT_ERRORS]: WireTypedSchemaValue;
}

export interface UniversalToolMiddlewareInvocation {
  readonly toolName: string;
  readonly toolMetadata: WireTool;
  readonly commandPath: readonly string[];
  readonly input: WireTypedSchemaValue;
  readonly stdin?: AsyncIterable<number>;
  readonly stdout?: ToolOutputWriter;
  readonly stderr?: ToolOutputWriter;
  readonly caller: Caller;
  /** Aborts when a cancel request of the middleware call reaches the guest code. */
  readonly signal: AbortSignal;
}

/** SDK-produced callback metadata, including forwarding function aliases. */
export interface UniversalToolMiddlewareInvocationView extends UniversalToolMiddlewareInvocation {
  readonly functionName: string;
  readonly functionMetadata: WireTool;
}

export interface UniversalToolMiddlewareContext<Parameters = {}> {
  readonly underlying: UniversalToolUnderlying;
  readonly parameters: Parameters;
}

export type UniversalToolMiddlewareInvoke<
  Parameters = {},
  Invocation extends UniversalToolMiddlewareInvocation = UniversalToolMiddlewareInvocation,
> = (
  invocation: Invocation,
  context: UniversalToolMiddlewareContext<Parameters>,
) => WireInvocationResult | Promise<WireInvocationResult>;

export interface UniversalToolMiddlewareOptions<
  Name extends string,
  ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
  Invocation extends UniversalToolMiddlewareInvocation = UniversalToolMiddlewareInvocation,
> {
  readonly name: Name;
  readonly version?: string;
  readonly aliases?: readonly string[];
  readonly doc?: DocInput;
  readonly parameterSchema?: ParameterSchema;
  /** Whether a reused tool result may skip this middleware. Defaults to `false`. */
  readonly skipOnCacheHit?: boolean;
  readonly invoke: UniversalToolMiddlewareInvoke<SchemaOutput<ParameterSchema>, Invocation>;
}

export interface ToolClientInvocationResult {
  readonly stdout?: AsyncIterable<ByteStreamItem>;
  readonly stderr?: AsyncIterable<ByteStreamItem>;
  readonly settledResult: Promise<SettledToolResult<WireSchemaValueTree | undefined>>;
  cancel(): void;
}

/** Raw WIT invocation seam used by typed tool clients. */
export interface ToolClientTransport {
  accept?(
    commandPath: readonly string[],
    input: WireTypedSchemaValue,
    stdin: ToolInputStream | undefined,
    at: import('golem:tool/host@0.1.0').Datetime | undefined,
  ): Promise<import('golem:agent/host@2.0.0').Invocation>;
  getInvocation?(id: InvocationId): import('golem:agent/host@2.0.0').Invocation;
  start(
    commandPath: readonly string[],
    input: WireTypedSchemaValue,
    stdin: ToolInputStream | undefined,
    stdout: boolean,
    stderr: boolean,
  ): ToolClientInvocationResult;
}

export type ToolClientFailurePhase = 'input' | 'invoke' | 'result';

export interface ToolClientFailureContext {
  readonly phase: ToolClientFailurePhase;
  readonly body: ExtendedCommandBody;
  readonly callName: string;
}

export type ToolClientFailureMapper = (
  error: unknown,
  context: ToolClientFailureContext,
) => unknown;

export type ToolInvokeErrorCause<Errors> =
  | Exclude<WireToolError, { readonly tag: 'custom-error' }>
  | Exclude<import('golem:core/types@2.0.0').RpcError, { readonly tag: 'remote-tool-error' }>
  | { readonly tag: 'tool'; readonly error: Errors }
  | {
      readonly tag: 'unknown-error';
      readonly name: string;
      readonly payload: WireTypedSchemaValue;
    };

export class ToolInvokeError<Errors = never> extends Error {
  readonly cause: ToolInvokeErrorCause<Errors>;

  constructor(cause: ToolInvokeErrorCause<Errors>) {
    super(formatToolInvokeError(cause));
    this.name = 'ToolInvokeError';
    this.cause = cause;
  }

  static tool<Errors>(error: Errors): ToolInvokeError<Errors> {
    return new ToolInvokeError({ tag: 'tool', error });
  }

  static function<Errors>(error: Errors): ToolInvokeError<Errors> {
    return ToolInvokeError.tool(error);
  }

  mapFunction<Mapped>(map: (error: Errors) => Mapped): ToolInvokeError<Mapped> {
    return this.mapTool(map);
  }

  mapTool<Mapped>(map: (error: Errors) => Mapped): ToolInvokeError<Mapped> {
    if (this.cause.tag !== 'tool') return this as unknown as ToolInvokeError<Mapped>;
    return ToolInvokeError.tool(map(this.cause.error));
  }
}

export interface ImplementedTool<Name extends string = string> {
  readonly name: Name;
}

export type ToolHelpError =
  | {
      readonly tag: 'invalid-command-path';
      readonly commandPath: readonly string[];
    }
  | {
      readonly tag: 'invalid-argument-name';
      readonly commandPath: readonly string[];
      readonly argumentName: string;
    };

export type ToolHelpResult =
  | { readonly tag: 'ok'; readonly value: string }
  | { readonly tag: 'err'; readonly error: ToolHelpError };

export type DocInput = string | Partial<Doc>;
export type RepeatableMode = 'repeated' | 'delimited' | 'either';

interface SurfaceOptions {
  readonly short?: string;
  readonly aliases?: readonly string[];
  readonly doc?: DocInput;
  readonly env?: string;
}

interface ValueOptions extends SurfaceOptions {
  readonly valueName?: string;
  readonly required?: boolean;
}

type RepeatableDefault<Value, MapLike extends boolean> = MapLike extends true ? Value : Value[];

export type OptionOptions<
  Value,
  MapLike extends boolean = Value extends ReadonlyMap<unknown, unknown> ? true : false,
> =
  | (ValueOptions & {
      readonly repeatable?: undefined;
      readonly delim?: never;
      readonly default?: Value;
      readonly optionalScalar?: boolean;
      readonly duplicateKeyPolicy?: never;
    })
  | (ValueOptions & {
      readonly repeatable: 'repeated';
      readonly delim?: never;
      readonly default?: RepeatableDefault<Value, MapLike>;
      readonly optionalScalar?: never;
      readonly duplicateKeyPolicy?: DuplicateKeyPolicy;
    })
  | (ValueOptions & {
      readonly repeatable: 'delimited' | 'either';
      readonly delim: string;
      readonly default?: RepeatableDefault<Value, MapLike>;
      readonly optionalScalar?: never;
      readonly duplicateKeyPolicy?: DuplicateKeyPolicy;
    });

export interface PositionalOptions<Value> {
  readonly env?: never;
  readonly envVar?: never;
  readonly doc?: DocInput;
  readonly valueName?: string;
  readonly required?: boolean;
  readonly default?: Value;
  readonly acceptsStdio?: boolean;
}

export interface TailOptions {
  readonly env?: never;
  readonly envVar?: never;
  readonly doc?: DocInput;
  readonly valueName?: string;
  readonly min?: number;
  readonly max?: number;
  readonly separator?: string;
  readonly verbatim?: boolean;
  readonly acceptsStdio?: boolean;
}

interface BooleanFlagOptions extends SurfaceOptions {
  readonly kind?: 'flag';
  readonly default?: boolean;
  readonly negatable?: boolean;
  readonly max?: never;
}

interface CountFlagOptions extends SurfaceOptions {
  readonly kind: 'count-flag';
  readonly max?: number;
  readonly default?: never;
  readonly negatable?: never;
}

export type FlagOptions = BooleanFlagOptions | CountFlagOptions;

export type GlobalValueOptions<Value, MapLike extends boolean = false> = OptionOptions<
  Value,
  MapLike
> & {
  readonly kind?: 'option';
};

export type GlobalFlagOptions = Omit<BooleanFlagOptions, 'kind'> & { readonly kind: 'flag' };

export type GlobalCountFlagOptions = CountFlagOptions;

export interface StreamOptions {
  readonly doc?: DocInput;
  readonly mime?: readonly string[];
  readonly required?: boolean;
}

export type FormatterInput =
  | string
  | ({ readonly name: string } & Partial<Omit<Formatter, 'name'>>);

export interface ReturnsOptions {
  readonly doc?: DocInput;
  readonly formatters?: readonly FormatterInput[];
  readonly defaultFormatter?: string;
}

interface ErrorOptionsBase {
  readonly kind: 'usage' | 'runtime';
  readonly exitCode: number;
  readonly doc?: DocInput;
}

export type ErrorOptions<Payload extends StandardSchemaV1 | undefined = undefined> =
  ErrorOptionsBase & { readonly payload?: Payload };

export type ConstraintRef = ExtendedRef;
export type ToolConstraint = ExtendedConstraint;

type ConstraintSide = ConstraintRef | readonly ConstraintRef[];

function refs(side: ConstraintSide): readonly ConstraintRef[] {
  return Array.isArray(side) ? [...side] : [side as ConstraintRef];
}

export const c = {
  present(name: string): ConstraintRef {
    return { tag: 'present', name };
  },
  valueIs(name: string, value: unknown): ConstraintRef {
    return { tag: 'value-is', name, value: { tag: 'deferred', value } };
  },
  requiresAll(values: readonly ConstraintRef[]): ToolConstraint {
    return { tag: 'requires-all', refs: [...values] };
  },
  allOrNone(values: readonly ConstraintRef[]): ToolConstraint {
    return { tag: 'all-or-none', refs: [...values] };
  },
  requiresAny(values: readonly ConstraintRef[]): ToolConstraint {
    return { tag: 'requires-any', refs: [...values] };
  },
  mutexGroups(groups: readonly (readonly ConstraintRef[])[]): ToolConstraint {
    return { tag: 'mutex-groups', groups: groups.map((group) => [...group]) };
  },
  implies(options: {
    readonly lhs: ConstraintSide;
    readonly rhs: ConstraintSide;
    readonly lhsQuant?: Quantifier;
    readonly rhsQuant?: Quantifier;
  }): ToolConstraint {
    return {
      tag: 'implies',
      lhsQuant: options.lhsQuant ?? 'all',
      lhs: refs(options.lhs),
      rhsQuant: options.rhsQuant ?? 'all',
      rhs: refs(options.rhs),
    };
  },
  forbids(options: {
    readonly lhs: ConstraintSide;
    readonly rhs: ConstraintSide;
    readonly lhsQuant?: Quantifier;
  }): ToolConstraint {
    return {
      tag: 'forbids',
      lhsQuant: options.lhsQuant ?? 'all',
      lhs: refs(options.lhs),
      rhs: refs(options.rhs),
    };
  },
} as const;

export class BodyBuilder<
  Args = {},
  Success = undefined,
  Errors = never,
  Stdin extends StreamPresence = 'none',
  Stdout extends StreamPresence = 'none',
  Stderr extends StreamPresence = 'none',
> {
  private constructor(private readonly value: ExtendedCommandBody) {}

  static start(): BodyBuilder {
    return new BodyBuilder({
      positionals: emptyPositionals(),
      options: [],
      flags: [],
      constraints: [],
      errors: [],
    });
  }

  promptHint(hint: string): BodyBuilder<Args, Success, Errors, Stdin, Stdout, Stderr> {
    return this.next({ ...this.value, promptHint: hint });
  }

  positional<
    const Name extends string,
    Schema extends StandardSchemaV1,
    const Options extends PositionalOptions<SchemaOutput<Schema>> = {},
  >(
    name: Name,
    schema: Schema & RejectLiveValues<[SchemaOutput<Schema>]>,
    options?: Options,
  ): BodyBuilder<
    AddBodyArgument<Args, Name, SchemaOutput<Schema>, PositionalIsRequired<Options>>,
    Success,
    Errors,
    Stdin,
    Stdout,
    Stderr
  > {
    const codec = compileToolSchema(schema, `positional ${name}`);
    if (options?.env !== undefined || options?.envVar !== undefined) {
      toolBuildError('invalid-metadata-value', `positional ${name} cannot declare env or envVar`);
    }
    if (hasOwn(options, 'default')) assertNotLiveValue(options?.default);
    const defaultValue = hasOwn(options, 'default')
      ? codecValue(codec, options?.default)
      : undefined;
    return this.next({
      ...this.value,
      positionals: {
        ...this.value.positionals,
        fixed: [
          ...this.value.positionals.fixed,
          {
            name,
            doc: normalizeDoc(options?.doc),
            valueName: options?.valueName,
            codec,
            default: defaultValue,
            required: options?.required ?? true,
            acceptsStdio: options?.acceptsStdio ?? false,
          },
        ],
      },
    });
  }

  tail<const Name extends string, Schema extends StandardSchemaV1>(
    name: Name,
    schema: Schema & RejectLiveValues<[SchemaOutput<Schema>]>,
    options: TailOptions = {},
  ): BodyBuilder<
    ReplaceTailArgument<Args, Name, SchemaOutput<Schema>[]>,
    Success,
    Errors,
    Stdin,
    Stdout,
    Stderr
  > {
    if (options.env !== undefined || options.envVar !== undefined) {
      toolBuildError('invalid-metadata-value', `tail ${name} cannot declare env or envVar`);
    }
    return this.next({
      ...this.value,
      positionals: {
        ...this.value.positionals,
        tail: {
          name,
          doc: normalizeDoc(options.doc),
          valueName: options.valueName,
          itemCodec: compileToolSchema(schema, `tail ${name}`),
          min: options.min ?? 0,
          max: options.max,
          separator: options.separator,
          verbatim: options.verbatim ?? false,
          acceptsStdio: options.acceptsStdio ?? false,
        },
      },
    });
  }

  option<
    const Name extends string,
    Schema extends StandardSchemaV1,
    const Options extends OptionOptions<SchemaOutput<Schema>, SchemaProducesMap<Schema>> = {},
  >(
    name: Name,
    schema: Schema & RejectLiveValues<[SchemaOutput<Schema>]>,
    options?: Options,
  ): BodyBuilder<
    AddBodyArgument<
      Args,
      Name,
      OptionValue<Schema, Options>,
      OptionIsRequired<Options>,
      OptionAliases<Options>
    >,
    Success,
    Errors,
    Stdin,
    Stdout,
    Stderr
  > {
    return this.next({
      ...this.value,
      options: [...this.value.options, buildOption(name, schema, options)],
    });
  }

  flag<const Name extends string, const Options extends FlagOptions = {}>(
    name: Name,
    options?: Options,
  ): BodyBuilder<
    AddBodyArgument<Args, Name, FlagValue<Options>, true, OptionAliases<Options>>,
    Success,
    Errors,
    Stdin,
    Stdout,
    Stderr
  > {
    return this.next({
      ...this.value,
      flags: [...this.value.flags, buildFlag(name, options)],
    });
  }

  constraint(
    constraint: ToolConstraint,
  ): BodyBuilder<Args, Success, Errors, Stdin, Stdout, Stderr> {
    return this.next({
      ...this.value,
      constraints: [...this.value.constraints, constraint],
    });
  }

  stdin<const Options extends StreamOptions>(
    options: Options,
  ): BodyBuilder<Args, Success, Errors, StreamState<Options>, Stdout, Stderr> {
    return this.next({ ...this.value, stdin: buildStream(options) });
  }

  stdout<const Options extends StreamOptions>(
    options: Options,
  ): BodyBuilder<Args, Success, Errors, Stdin, StreamState<Options>, Stderr> {
    return this.next({ ...this.value, stdout: buildStream(options) });
  }

  stderr<const Options extends StreamOptions>(
    options: Options,
  ): BodyBuilder<Args, Success, Errors, Stdin, Stdout, StreamState<Options>> {
    return this.next({ ...this.value, stderr: buildStream(options) });
  }

  returns<Schema extends StandardSchemaV1>(
    schema: Schema & RejectLiveValues<[SchemaOutput<Schema>]>,
    options: ReturnsOptions = {},
  ): BodyBuilder<Args, SuccessOutput<Schema>, Errors, Stdin, Stdout, Stderr> {
    const codec = compileToolSchema(schema, 'result');
    let result: ExtendedResultSpec | undefined;
    if (codec.isUnit) {
      if (options.formatters !== undefined || options.defaultFormatter !== undefined) {
        toolBuildError('invalid-metadata-value', 'unit tool results cannot declare formatters');
      }
    } else {
      const formatters = (options.formatters ?? ['default']).map(normalizeFormatter);
      result = {
        codec,
        doc: normalizeDoc(options.doc),
        formatters,
        defaultFormatter: options.defaultFormatter ?? formatters[0]?.name ?? 'default',
      };
    }
    return this.next({ ...this.value, result });
  }

  error<const Name extends string>(
    name: Name,
    options: ErrorOptions,
  ): BodyBuilder<Args, Success, Errors | ToolErr<Name>, Stdin, Stdout, Stderr>;
  error<const Name extends string, Payload extends StandardSchemaV1>(
    name: Name,
    options: ErrorOptions<Payload> & {
      readonly payload: Payload & RejectLiveValues<[SchemaOutput<Payload>]>;
    },
  ): BodyBuilder<
    Args,
    Success,
    Errors | ToolErr<Name, SchemaOutput<Payload>>,
    Stdin,
    Stdout,
    Stderr
  >;
  error(
    name: string,
    options: ErrorOptions<StandardSchemaV1 | undefined>,
  ): BodyBuilder<Args, Success, Errors | ToolErr<string, unknown>, Stdin, Stdout, Stderr> {
    const errorCase: ExtendedErrorCase = {
      name,
      doc: normalizeDoc(options.doc),
      kind: options.kind === 'usage' ? 'usage-error' : 'runtime-error',
      exitCode: options.exitCode,
      payloadCodec: options.payload
        ? compileToolSchema(options.payload, `error ${name}`)
        : undefined,
    };
    return this.next({ ...this.value, errors: [...this.value.errors, errorCase] });
  }

  private next<
    NextArgs,
    NextSuccess,
    NextErrors,
    NextStdin extends StreamPresence,
    NextStdout extends StreamPresence,
    NextStderr extends StreamPresence,
  >(
    value: ExtendedCommandBody,
  ): BodyBuilder<NextArgs, NextSuccess, NextErrors, NextStdin, NextStdout, NextStderr> {
    return new BodyBuilder(value);
  }

  build(): ExtendedCommandBody {
    return this.value;
  }
}

const BUILD_TOOL = Symbol('golem.tool.build');
export type AnyToolDefinition = CommandBuilder<any, any, any, any, true>;
let bindToolClient:
  | (<Definition extends AnyToolDefinition>(
      definition: Definition,
      options?: ToolClientOptions,
    ) => ToolClient<Definition>)
  | undefined;

/** @internal Register the host-specific client constructor outside host-neutral tool metadata. */
export function registerToolClientFactory(factory: typeof bindToolClient): void {
  bindToolClient = factory;
}

export class CommandBuilder<
  Name extends string,
  Globals = {},
  Body extends AnyToolBodyModel | undefined = undefined,
  Children = {},
  Root extends boolean = false,
> {
  private implemented = false;
  private compiled?: ExtendedToolType;

  private constructor(
    readonly name: Name,
    private readonly node: ExtendedCommandNode,
    private readonly toolVersion: string,
    private readonly commandAnnotations?: CommandAnnotations,
    private readonly subtreeForwards: readonly SubtreeForward[] = [],
    private readonly requiresFilesystem = false,
    private readonly httpMount?: ToolHttpMount,
  ) {}

  static root<const Name extends string>(
    name: Name,
    requiresFilesystem = false,
  ): CommandBuilder<Name, {}, undefined, {}, true> {
    return new CommandBuilder(name, emptyCommand(name), '0.0.0', undefined, [], requiresFilesystem);
  }

  /** Construct the exact typed client owned by this tool definition. */
  client(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    options?: ToolClientOptions,
  ): ToolClient<CommandBuilder<Name, Globals, Body, Children, true>> {
    if (!bindToolClient) throw new Error('Tool client runtime is unavailable in this guest world');
    return bindToolClient(this, options);
  }

  private static child<const Name extends string>(name: Name): CommandBuilder<Name> {
    return new CommandBuilder(name, emptyCommand(name), '0.0.0');
  }

  version(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    version: string,
  ): CommandBuilder<Name, Globals, Body, Children, true> {
    return new CommandBuilder(
      this.name,
      this.node,
      version,
      this.commandAnnotations,
      this.subtreeForwards,
      this.requiresFilesystem,
      this.httpMount,
    );
  }

  /** Declare the tool mount or this command's endpoint/prefix. */
  http(
    spec: HttpEndpointSpec | HttpPrefixSpec | (Root extends true ? HttpMountSpec : never),
  ): CommandBuilder<Name, Globals, Body, Children, Root> {
    if ('method' in spec || 'prefix' in spec) {
      return this.next({ ...this.node, http: compileToolHttp(spec) });
    }
    return new CommandBuilder(
      this.name,
      this.node,
      this.toolVersion,
      this.commandAnnotations,
      this.subtreeForwards,
      this.requiresFilesystem,
      compileToolMount(spec),
    );
  }

  doc(doc: DocInput): CommandBuilder<Name, Globals, Body, Children, Root> {
    return this.next({ ...this.node, doc: normalizeDoc(doc) });
  }

  aliases(...aliases: readonly string[]): CommandBuilder<Name, Globals, Body, Children, Root> {
    return this.next({ ...this.node, aliases: [...this.node.aliases, ...aliases] });
  }

  annotations(
    annotations: CommandAnnotationsOptions,
  ): CommandBuilder<Name, Globals, Body, Children, Root> {
    return new CommandBuilder(
      this.name,
      this.node,
      this.toolVersion,
      normalizeAnnotations(annotations),
      this.subtreeForwards,
      this.requiresFilesystem,
      this.httpMount,
    );
  }

  global<
    const ArgumentName extends string,
    Schema extends StandardSchemaV1,
    const Options extends GlobalValueOptions<SchemaOutput<Schema>, SchemaProducesMap<Schema>> = {},
  >(
    name: ArgumentName,
    schema: Schema,
    options?: Options,
  ): CommandBuilder<
    Name,
    AddGlobalArgument<
      Globals,
      ArgumentName,
      OptionValue<Schema, Options>,
      OptionIsRequired<Options>,
      Options
    >,
    Body,
    Children,
    Root
  >;
  global<
    const ArgumentName extends string,
    Schema extends StandardSchemaV1<unknown, boolean>,
    const Options extends GlobalFlagOptions,
  >(
    name: ArgumentName,
    schema: Schema,
    options: Options,
  ): CommandBuilder<
    Name,
    AddGlobalArgument<Globals, ArgumentName, boolean, true, Options>,
    Body,
    Children,
    Root
  >;
  global<const ArgumentName extends string, const Options extends GlobalCountFlagOptions>(
    name: ArgumentName,
    options: Options,
  ): CommandBuilder<
    Name,
    AddGlobalArgument<Globals, ArgumentName, number, true, Options>,
    Body,
    Children,
    Root
  >;
  global(
    name: string,
    schemaOrOptions: StandardSchemaV1 | GlobalCountFlagOptions,
    options?: GlobalValueOptions<unknown> | GlobalFlagOptions,
  ): CommandBuilder<Name, object, Body, Children, Root> {
    let globals: ExtendedGlobals;
    if (isStandardSchema(schemaOrOptions)) {
      if (options?.kind === 'flag') {
        globals = {
          ...this.node.globals,
          flags: [...this.node.globals.flags, buildFlag(name, options)],
        };
      } else {
        globals = {
          ...this.node.globals,
          options: [
            ...this.node.globals.options,
            buildOption(name, schemaOrOptions, options as GlobalValueOptions<unknown>),
          ],
        };
      }
    } else {
      globals = {
        ...this.node.globals,
        flags: [...this.node.globals.flags, buildFlag(name, schemaOrOptions)],
      };
    }
    return this.next({ ...this.node, globals });
  }

  body<Built extends BodyBuilder<any, any, any, any, any>>(
    build: (body: BodyBuilder) => Built,
  ): CommandBuilder<Name, Globals, BodyModelOf<Built>, Children, Root> {
    const body = build(BodyBuilder.start());
    if (!(body instanceof BodyBuilder)) {
      toolBuildError('invalid-metadata-value', 'tool body callback must return its body builder');
    }
    return this.next({ ...this.node, body: body.build() });
  }

  command<
    const ChildName extends string,
    ChildGlobals,
    ChildBody extends AnyToolBodyModel | undefined,
    ChildChildren,
  >(
    name: ChildName,
    subtree: ToolDefinition<ChildName, ChildGlobals, ChildBody, ChildChildren>,
  ): CommandBuilder<
    Name,
    Globals,
    Body,
    Children & {
      [Key in ChildName]: ToolSubtreeModel<
        ToolCommandModel<ChildName, ChildGlobals, ChildBody, ChildChildren>
      >;
    },
    Root
  >;
  command<const ChildName extends string, Built extends CommandBuilder<any, any, any, any, false>>(
    name: ChildName,
    build: (command: CommandBuilder<ChildName>) => Built,
  ): CommandBuilder<
    Name,
    Globals,
    Body,
    Children & { [Key in ChildName]: ToolCommandModelOf<Built> },
    Root
  >;
  command(name: string, buildOrSubtree: unknown): CommandBuilder<any, any, any, any, any> {
    if (buildOrSubtree instanceof CommandBuilder) {
      const childTool = new ExtendedToolType(
        buildOrSubtree.toolVersion,
        buildOrSubtree.finalizeNode(),
      );
      const graft = graftSubtree(childTool, { expectedName: name });
      return this.next(
        {
          ...this.node,
          subcommands: [...this.node.subcommands, graft],
        },
        [...this.subtreeForwards, { pathPrefix: [graft.name], childToolName: childTool.toolName }],
      );
    }

    if (typeof buildOrSubtree !== 'function') {
      toolBuildError(
        'invalid-metadata-value',
        `tool command "${name}" must be built by a callback or grafted definition`,
      );
    }
    const child = buildOrSubtree(CommandBuilder.child(name));
    if (!(child instanceof CommandBuilder) || child.name !== name) {
      toolBuildError(
        'invalid-metadata-value',
        `tool command callback for "${name}" must return that command's builder`,
      );
    }
    return this.next(
      {
        ...this.node,
        subcommands: [...this.node.subcommands, child.finalizeNode()],
      },
      [
        ...this.subtreeForwards,
        ...child.subtreeForwards.map((forward) => ({
          ...forward,
          pathPrefix: [child.name, ...forward.pathPrefix],
        })),
      ],
    );
  }

  middleware<
    const MiddlewareName extends string,
    ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
  >(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    options: TransparentToolMiddlewareOptions<
      MiddlewareName,
      CommandBuilder<Name, Globals, Body, Children, true>,
      ParameterSchema
    >,
  ): ImplementedToolMiddleware<MiddlewareName>;
  middleware<
    const MiddlewareName extends string,
    ExpectedDefinition extends AnyToolDefinition,
    ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
  >(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    options: AdapterToolMiddlewareOptions<
      MiddlewareName,
      CommandBuilder<Name, Globals, Body, Children, true>,
      ExpectedDefinition,
      ParameterSchema
    >,
  ): ImplementedToolMiddleware<MiddlewareName>;
  middleware(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    options: ToolMiddlewareMetadataOptions<string> & {
      readonly wraps?: AnyToolDefinition;
      readonly implementation: object;
    },
  ): ImplementedToolMiddleware<string> {
    try {
      ToolMiddlewareRegistry.registerSource(options.name, () => {
        if (!isImplementationObject(options.implementation)) {
          throw new Error(`tool middleware "${options.name}" implementation must be an object`);
        }
        const metadata = normalizeMiddlewareMetadata(options);
        const presented = this[BUILD_TOOL]();
        let expected = presented;
        if (options.wraps !== undefined) {
          if (!(options.wraps instanceof CommandBuilder)) {
            throw new Error(`tool middleware "${options.name}" wraps must be a tool definition`);
          }
          expected = options.wraps[BUILD_TOOL]();
        }
        return {
          kind: 'monomorphic',
          ...metadata,
          parameterCodec:
            options.parameterSchema === undefined
              ? emptyMiddlewareParameterCodec
              : compileToolSchema(options.parameterSchema, `middleware ${options.name} parameters`),
          presented,
          expected,
          runtime: bindToolImplementation(presented, options.implementation, []),
        };
      });
    } catch (error) {
      ToolMiddlewareRegistry.recordRegistrationError(
        options.name,
        `Registration failed: ${errorMessage(error)}`,
      );
    }
    return { name: options.name };
  }

  implement(
    this: CommandBuilder<Name, Globals, Body, Children, true>,
    implementation: ToolImplementation<CommandBuilder<Name, Globals, Body, Children, true>>,
  ): ImplementedTool<Name> {
    if (this.implemented) {
      ToolRegistry.recordRegistrationError(
        this.name,
        'Implementation failed: implement() was called more than once for this definition',
      );
      return { name: this.name };
    }
    this.implemented = true;
    try {
      ToolRegistry.registerImplementation(this.name, () => {
        const tool = this[BUILD_TOOL]();
        const runtime = bindToolImplementation(
          tool,
          implementation as object,
          this.subtreeForwards,
        );
        return { tool, runtime };
      });
    } catch (error) {
      ToolRegistry.recordRegistrationError(
        this.name,
        `Implementation failed: ${error instanceof Error ? error.message : String(error)}`,
      );
    }
    return { name: this.name };
  }

  private next<NextGlobals, NextBody extends AnyToolBodyModel | undefined, NextChildren>(
    node: ExtendedCommandNode,
    subtreeForwards: readonly SubtreeForward[] = this.subtreeForwards,
  ): CommandBuilder<Name, NextGlobals, NextBody, NextChildren, Root> {
    return new CommandBuilder(
      this.name,
      node,
      this.toolVersion,
      this.commandAnnotations,
      subtreeForwards,
      this.requiresFilesystem,
      this.httpMount,
    );
  }

  private finalizeNode(): ExtendedCommandNode {
    if (this.commandAnnotations && !this.node.body) {
      toolBuildError(
        'invalid-metadata-value',
        `command "${this.name}" declares annotations but has no body`,
      );
    }
    return this.node.body
      ? { ...this.node, body: { ...this.node.body, annotations: this.commandAnnotations } }
      : this.node;
  }

  [BUILD_TOOL](this: CommandBuilder<Name, Globals, Body, Children, true>): ExtendedToolType {
    if (this.compiled) return this.compiled;
    const tool = normalizeExtendedTool(
      new ExtendedToolType(
        this.toolVersion,
        this.finalizeNode(),
        this.requiresFilesystem,
        this.httpMount,
      ),
    );
    validateTypeScriptProjection(tool);
    this.compiled = tool;
    return this.compiled;
  }
}

export type ToolDefinition<
  Name extends string = string,
  Globals = {},
  Body extends AnyToolBodyModel | undefined = undefined,
  Children = {},
> = CommandBuilder<Name, Globals, Body, Children, true>;

export function toolDefinition<const Name extends string>(
  name: Name,
  options: { requiresFilesystem?: boolean } = {},
): ToolDefinition<Name> {
  return CommandBuilder.root(name, options.requiresFilesystem ?? false);
}

export function universalToolMiddleware<
  const Name extends string,
  ParameterSchema extends StandardSchemaV1 = StandardSchemaV1<{}, {}>,
>(
  options: UniversalToolMiddlewareOptions<
    Name,
    ParameterSchema,
    UniversalToolMiddlewareInvocationView
  >,
): ImplementedToolMiddleware<Name> {
  try {
    ToolMiddlewareRegistry.registerSource(options.name, () => {
      if (typeof options.invoke !== 'function') {
        throw new Error(`universal tool middleware "${options.name}" invoke must be a function`);
      }
      return {
        kind: 'universal',
        ...normalizeMiddlewareMetadata(options),
        parameterCodec:
          options.parameterSchema === undefined
            ? emptyMiddlewareParameterCodec
            : compileToolSchema(options.parameterSchema, `middleware ${options.name} parameters`),
        invoke: options.invoke,
      };
    });
  } catch (error) {
    ToolMiddlewareRegistry.recordRegistrationError(
      options.name,
      `Registration failed: ${errorMessage(error)}`,
    );
  }
  return { name: options.name };
}

/** Finalize a tool definition into the shared extended model used by tool runtime layers. */
export function getExtendedToolDefinition<Definition extends AnyToolDefinition>(
  definition: Definition,
): ExtendedToolType {
  return definition[BUILD_TOOL]();
}

/** Assemble a typed tool client over an injected invocation transport. */
export function createToolClient<Definition extends AnyToolDefinition>(
  definition: Definition,
  transport: ToolClientTransport,
  mapFailure: ToolClientFailureMapper,
): ToolClient<Definition> {
  const tool = getExtendedToolDefinition(definition);
  return createToolClientForExtendedTool(tool, transport, mapFailure) as ToolClient<Definition>;
}

/** @internal Assemble a projected client from an already normalized tool definition. */
export function createToolClientForExtendedTool(
  tool: ExtendedToolType,
  transport: ToolClientTransport,
  mapFailure: ToolClientFailureMapper,
): object {
  const result: Record<string, unknown> = {};

  if (tool.root.body) {
    defineClientMember(
      result,
      tool.root.name,
      createToolClientMethod(tool, tool.root, [], transport, mapFailure),
    );
  }
  tool.root.subcommands.forEach((child) => {
    defineClientMember(
      result,
      child.name,
      assembleToolClientNode(tool, child, [child.name], transport, mapFailure),
    );
  });

  return result;
}

function assembleToolClientNode(
  tool: ExtendedToolType,
  node: ExtendedCommandNode,
  commandPath: readonly string[],
  transport: ToolClientTransport,
  mapFailure: ToolClientFailureMapper,
): unknown {
  const result: Record<string, unknown> | ((args: Record<string, unknown>) => unknown) = node.body
    ? createToolClientMethod(tool, node, commandPath, transport, mapFailure)
    : {};

  node.subcommands.forEach((child) => {
    defineClientMember(
      result,
      child.name,
      assembleToolClientNode(tool, child, [...commandPath, child.name], transport, mapFailure),
    );
  });
  return result;
}

function defineClientMember(target: object, name: string, value: unknown): void {
  Object.defineProperty(target, name, {
    value,
    enumerable: true,
    configurable: true,
    writable: false,
  });
}

function createToolClientMethod(
  tool: ExtendedToolType,
  node: ExtendedCommandNode,
  commandPath: readonly string[],
  transport: ToolClientTransport,
  mapFailure: ToolClientFailureMapper,
): (args: Record<string, unknown>) => unknown {
  const body = node.body;
  if (!body) throw new Error(`tool command "${node.name}" has no callable body`);
  const commandBody = body;
  const inputModel = tool.canonicalInputModel(node);
  const callName = [tool.toolName, ...commandPath].join(' ');

  const invoke = (args: Record<string, unknown>): unknown => {
    if (!commandBody.stdout && !commandBody.stderr) {
      return Promise.resolve()
        .then(() => prepareInput(true))
        .then(({ input, stdin }) => startToolClientCall(input, stdin))
        .catch((error) => {
          throw mapFailure(error, { phase: 'input', body: commandBody, callName });
        });
    }
    const prepared = prepareStartedInput();
    if (prepared instanceof Promise) {
      let cancelled = false;
      const deferred = deferredStartedToolInvocation(
        prepared.then(({ input, stdin }) => {
          if (cancelled)
            return withWireValueOwnership(input, () => {
              throw { tag: 'cancelled', val: 'tool invocation cancelled' };
            });
          return startToolClientCall(input, stdin);
        }) as Promise<StartedToolInvocation<unknown>>,
        commandBody.stdout !== undefined,
        commandBody.stderr !== undefined,
      );
      const cancel = deferred.cancel;
      deferred.cancel = () => {
        cancelled = true;
        cancel();
      };
      return deferred;
    }
    return startToolClientCall(prepared.input, prepared.stdin);

    function prepareStartedInput():
      | { input: WireTypedSchemaValue; stdin?: ToolInputStream }
      | Promise<{ input: WireTypedSchemaValue; stdin?: ToolInputStream }> {
      try {
        const { canonicalInput, stdin } = canonicalizeInput();
        const input = inputModel.encodeWireForStartedInvocation(canonicalInput);
        return input instanceof Promise
          ? input
              .then((value) => ({ input: value, stdin }))
              .catch((error) => {
                throw mapFailure(error, { phase: 'input', body: commandBody, callName });
              })
          : { input, stdin };
      } catch (error) {
        throw mapFailure(error, { phase: 'input', body: commandBody, callName });
      }
    }

    function prepareInput(
      asynchronous: true,
    ): Promise<{ input: WireTypedSchemaValue; stdin?: ToolInputStream }>;
    function prepareInput(asynchronous: false): {
      input: WireTypedSchemaValue;
      stdin?: ToolInputStream;
    };
    function prepareInput(
      asynchronous: boolean,
    ):
      | { input: WireTypedSchemaValue; stdin?: ToolInputStream }
      | Promise<{ input: WireTypedSchemaValue; stdin?: ToolInputStream }> {
      try {
        const { canonicalInput, stdin } = canonicalizeInput();
        return asynchronous
          ? inputModel.encodeWireAsync(canonicalInput).then((input) => ({ input, stdin }))
          : { input: inputModel.encodeWire(canonicalInput), stdin };
      } catch (error) {
        throw mapFailure(error, { phase: 'input', body: commandBody, callName });
      }
    }

    function canonicalizeInput() {
      if (!isImplementationObject(args)) {
        throw new Error('tool client arguments must be an object');
      }
      const canonicalInput = Object.fromEntries(
        inputModel.fields.map((field) => {
          const projectedName = camelCase(field.name);
          return [field.name, hasOwn(args, projectedName) ? args[projectedName] : undefined];
        }),
      );
      const stdin = commandBody.stdin ? (args.stdin as ToolInputStream | undefined) : undefined;
      if (stdin !== undefined && !isReadableStream(stdin)) {
        throw new Error('stdin must be a readable stream');
      }
      if (commandBody.stdin?.required && stdin === undefined) {
        throw new Error('required stdin stream is missing');
      }
      return { canonicalInput, stdin };
    }

    function startToolClientCall(
      input: WireTypedSchemaValue,
      stdin: ToolInputStream | undefined,
    ): unknown {
      let invocation: ToolClientInvocationResult;
      try {
        invocation = transport.start(
          commandPath,
          input,
          stdin,
          commandBody.stdout !== undefined,
          commandBody.stderr !== undefined,
        );
      } catch (error) {
        const failure = mapFailure(error, { phase: 'invoke', body: commandBody, callName });
        if (failure instanceof Promise) {
          const settled = failure.then(
            (reason): SettledToolResult<never> => ({ status: 'rejected', reason }),
            (reason): SettledToolResult<never> => ({ status: 'rejected', reason }),
          );
          return commandBody.stdout || commandBody.stderr
            ? startedToolInvocation(undefined, undefined, settled, () => {})
            : resultFromSettledToolResult(settled);
        }
        throw failure;
      }

      const settledResult = mapSettledToolResult(
        invocation.settledResult,
        async (terminal) => {
          try {
            return await decodeToolClientResult(commandBody, terminal, callName);
          } catch (error) {
            throw await mapFailure(error, { phase: 'result', body: commandBody, callName });
          }
        },
        (error) => mapFailure(error, { phase: 'result', body: commandBody, callName }),
      );
      if (!commandBody.stdout && !commandBody.stderr) {
        return resultFromSettledToolResult(settledResult);
      }
      if (commandBody.stdout && !invocation.stdout) {
        invocation.cancel();
        throw mapFailure(new Error('required stdout stream is missing'), {
          phase: 'result',
          body: commandBody,
          callName,
        });
      }
      if (invocation.stdout !== undefined && !isAsyncIterable(invocation.stdout)) {
        invocation.cancel();
        throw mapFailure(new Error('stdout must be an async iterable'), {
          phase: 'result',
          body: commandBody,
          callName,
        });
      }
      if (commandBody.stderr && !invocation.stderr) {
        invocation.cancel();
        throw mapFailure(new Error('required stderr stream is missing'), {
          phase: 'result',
          body: commandBody,
          callName,
        });
      }
      if (invocation.stderr !== undefined && !isAsyncIterable(invocation.stderr)) {
        invocation.cancel();
        throw mapFailure(new Error('stderr must be an async iterable'), {
          phase: 'result',
          body: commandBody,
          callName,
        });
      }
      return startedToolInvocation(invocation.stdout, invocation.stderr, settledResult, () =>
        invocation.cancel(),
      );
    }
  };
  const wrap = (raw: import('golem:agent/host@2.0.0').Invocation) =>
    Invocation.fromTool(raw, async (terminal) => {
      if (terminal.tag === 'err')
        throw await mapFailure(terminal.val, { phase: 'result', body: commandBody, callName });
      try {
        return await decodeToolClientResult(commandBody, terminal.val, callName);
      } catch (error) {
        throw await mapFailure(error, { phase: 'result', body: commandBody, callName });
      }
    });
  const accept = async (
    args: Record<string, unknown>,
    at?: import('golem:tool/host@0.1.0').Datetime,
  ) => {
    if (!transport.accept) throw new Error('The transport does not support invocation handles');
    const canonical = Object.fromEntries(
      inputModel.fields.map((field) => [field.name, args[camelCase(field.name)]]),
    );
    const input = await inputModel.encodeWireAsync(canonical);
    try {
      return wrap(
        await transport.accept(commandPath, input, args.stdin as ToolInputStream | undefined, at),
      );
    } catch (error) {
      throw await mapFailure(error, { phase: 'invoke', body: commandBody, callName });
    }
  };
  Object.assign(invoke, {
    trigger: (args: Record<string, unknown>) => accept(args),
    schedule: (at: import('golem:tool/host@0.1.0').Datetime, args: Record<string, unknown>) =>
      accept(args, at),
    getInvocation: (id: InvocationId) => {
      if (!transport.getInvocation)
        throw new Error('The transport does not support invocation handles');
      return wrap(transport.getInvocation(id));
    },
  });
  return invoke;
}

function decodeToolClientResult(
  body: ExtendedCommandBody,
  result: WireSchemaValueTree | undefined,
  callName: string,
): unknown {
  if (!body.result) {
    if (result === undefined) return undefined;
    return withWireTreeOwnership(result, () => {
      throw new Error('unit command returned an unexpected result');
    });
  }
  if (result === undefined) throw new Error('structured command result is missing');
  const { codec } = body.result;
  const position = `${callName} result`;
  return withWireTreeOwnership(result, (lift) => {
    if (codec.direct) return decodeDirectWireValue(codec, result, position);
    preflightWitValueTree(result.valueNodes, result.root);
    return decodeSchemaValue(codec, lift(), position);
  });
}

interface ToolUnderlyingInvocationResult {
  readonly result: Promise<WireTypedSchemaValue | undefined>;
  readonly stdout?: AsyncIterable<number>;
  readonly stderr?: AsyncIterable<number>;
  cancel(): void;
}

interface ToolUnderlyingTransport {
  invoke(
    commandPath: readonly string[],
    input: WireTypedSchemaValue,
    stdin: AsyncIterable<number> | undefined,
  ): ToolUnderlyingInvocationResult | Promise<ToolUnderlyingInvocationResult>;
}

/** @internal Assemble the completion-returning client exposed to a tool middleware. */
export function createToolUnderlyingForExtendedTool(
  tool: ExtendedToolType,
  transport: ToolUnderlyingTransport,
  mapFailure: ToolClientFailureMapper,
): object {
  const result: Record<string, unknown> = {};

  if (tool.root.body) {
    defineClientMember(
      result,
      tool.root.name,
      createToolUnderlyingMethod(tool, tool.root, [], transport, mapFailure),
    );
  }
  tool.root.subcommands.forEach((child) => {
    defineClientMember(
      result,
      child.name,
      assembleToolUnderlyingNode(tool, child, [child.name], transport, mapFailure),
    );
  });

  return result;
}

function assembleToolUnderlyingNode(
  tool: ExtendedToolType,
  node: ExtendedCommandNode,
  commandPath: readonly string[],
  transport: ToolUnderlyingTransport,
  mapFailure: ToolClientFailureMapper,
): unknown {
  const result: Record<string, unknown> | ((args: Record<string, unknown>) => Promise<unknown>) =
    node.body ? createToolUnderlyingMethod(tool, node, commandPath, transport, mapFailure) : {};

  node.subcommands.forEach((child) => {
    defineClientMember(
      result,
      child.name,
      assembleToolUnderlyingNode(tool, child, [...commandPath, child.name], transport, mapFailure),
    );
  });
  return result;
}

function createToolUnderlyingMethod(
  tool: ExtendedToolType,
  node: ExtendedCommandNode,
  commandPath: readonly string[],
  transport: ToolUnderlyingTransport,
  mapFailure: ToolClientFailureMapper,
): (args: Record<string, unknown>) => Promise<unknown> {
  const body = node.body;
  if (!body) throw new Error(`tool command "${node.name}" has no callable body`);
  const inputModel = tool.canonicalInputModel(node);
  const callName = [tool.toolName, ...commandPath].join(' ');

  const start = async (args: Record<string, unknown>): Promise<any> => {
    let input: WireTypedSchemaValue;
    let stdin: AsyncIterable<number> | undefined;
    try {
      if (!isImplementationObject(args)) {
        throw new Error('tool client arguments must be an object');
      }
      const canonicalInput = Object.fromEntries(
        inputModel.fields.map((field) => {
          const projectedName = camelCase(field.name);
          return [field.name, hasOwn(args, projectedName) ? args[projectedName] : undefined];
        }),
      );
      input = inputModel.encodeWire(canonicalInput);
      stdin = body.stdin ? (args.stdin as AsyncIterable<number> | undefined) : undefined;
      if (stdin !== undefined && !isAsyncIterable(stdin)) {
        throw new Error('stdin must be an async iterable');
      }
      if (body.stdin?.required && stdin === undefined) {
        throw new Error('required stdin stream is missing');
      }
    } catch (error) {
      throw mapFailure(error, { phase: 'input', body, callName });
    }

    let invocation: ToolUnderlyingInvocationResult;
    try {
      invocation = await transport.invoke(commandPath, input, stdin);
    } catch (error) {
      throw await mapFailure(error, { phase: 'invoke', body, callName });
    }

    try {
      validateToolUnderlyingOutputs(body, invocation);
      let result: Promise<unknown> | undefined;
      return {
        ...(invocation.stdout === undefined ? {} : { stdout: invocation.stdout }),
        ...(invocation.stderr === undefined ? {} : { stderr: invocation.stderr }),
        cancel: () => invocation.cancel(),
        get result() {
          return (result ??= invocation.result.then(
            async (result) => {
              try {
                return await decodeToolUnderlyingResult(body, result, callName);
              } catch (error) {
                throw await mapFailure(error, { phase: 'result', body, callName });
              }
            },
            async (error) => {
              throw await mapFailure(error, { phase: 'result', body, callName });
            },
          ));
        },
      };
    } catch (error) {
      await Promise.all([
        closeAsyncIterable(invocation.stdout),
        closeAsyncIterable(invocation.stderr),
      ]);
      throw await mapFailure(error, { phase: 'result', body, callName });
    }
  };
  const invoke = async (args: Record<string, unknown>): Promise<unknown> => {
    const invocation = await start(args);
    if (body.stdout || body.stderr) {
      await Promise.all([
        closeAsyncIterable(invocation.stdout),
        closeAsyncIterable(invocation.stderr),
      ]);
      throw new Error('output-bearing underlying invocations must use the start method');
    }
    const result = await invocation.result;
    return result;
  };
  Object.defineProperty(invoke, 'start', { value: start });
  return invoke;
}

function validateToolUnderlyingOutputs(
  body: ExtendedCommandBody,
  invocation: ToolUnderlyingInvocationResult,
): void {
  const hasStdout = invocation.stdout !== undefined;

  if (hasStdout && !isAsyncIterable(invocation.stdout)) {
    throw new Error('stdout must be an async iterable');
  }
  if (!body.stdout && hasStdout) {
    throw new Error('command returned undeclared stdout');
  }
  if (body.stdout?.required && !hasStdout) {
    throw new Error('required stdout stream is missing');
  }

  const hasStderr = invocation.stderr !== undefined;
  if (hasStderr && !isAsyncIterable(invocation.stderr)) {
    throw new Error('stderr must be an async iterable');
  }
  if (!body.stderr && hasStderr) {
    throw new Error('command returned undeclared stderr');
  }
  if (body.stderr?.required && !hasStderr) {
    throw new Error('required stderr stream is missing');
  }
}

function decodeToolUnderlyingResult(
  body: ExtendedCommandBody,
  result: WireTypedSchemaValue | undefined,
  callName: string,
): unknown {
  const hasResult = result !== undefined;
  if (!body.result && hasResult)
    return withWireValueOwnership(result!, () => {
      throw new Error('unit command returned an unexpected result');
    });
  if (body.result && !hasResult) throw new Error('structured command result is missing');

  return body.result
    ? decodeWireValue(body.result.codec, result!, `${callName} result`)
    : undefined;
}

function isReadableStream(value: unknown): value is ToolInputStream {
  return (
    value !== null &&
    (typeof value === 'object' || typeof value === 'function') &&
    typeof (value as Record<PropertyKey, unknown>).getReader === 'function'
  );
}

export function decodeDeclaredToolError(
  body: ExtendedCommandBody,
  wireError: Extract<WireToolError, { readonly tag: 'custom-error' }>['val'],
  callName: string,
):
  | Promise<never>
  | ToolErr<string, unknown>
  | ToolErr<string>
  | {
      readonly tag: 'unknown-error';
      readonly name: string;
      readonly payload: WireTypedSchemaValue;
    } {
  return withWireValueOwnership(wireError.payload, (lift) => {
    if (typeof wireError.name !== 'string') throw new Error('custom error name must be a string');
    const errorCase = body.errors.find((candidate) => candidate.name === wireError.name);
    if (!errorCase) {
      preflightWitTypedSchemaValue(wireError.payload);
      return { tag: 'unknown-error', name: wireError.name, payload: wireError.payload };
    }

    validateWireSchema(
      errorCase.payloadCodec?.graph ?? { defs: new Map(), root: t.tuple([]) },
      wireError.payload,
      `${callName} custom error "${errorCase.name}"`,
    );
    const payload = lift();
    if (!errorCase.payloadCodec) {
      if (payload.value.tag !== 'tuple' || payload.value.elements.length !== 0) {
        throw new Error(`remote custom error "${errorCase.name}" has a non-unit payload`);
      }
      return err(errorCase.name);
    }
    const decoded = decodeSchemaValue(
      errorCase.payloadCodec,
      payload.value,
      `${callName} custom error "${errorCase.name}"`,
    );
    return err(errorCase.name, decoded);
  });
}

function decodeWireValue(
  codec: SchemaCodec,
  wire: WireTypedSchemaValue,
  position: string,
): unknown {
  return withWireValueOwnership(wire, (lift) => {
    if (codec.direct) return decodeDirectWireValue(codec, wire.value, position);
    validateWireSchema(codec.graph, wire, position);
    return decodeSchemaValue(codec, lift().value, position);
  });
}

function decodeDirectWireValue(
  codec: SchemaCodec,
  tree: WireSchemaValueTree,
  position: string,
): unknown {
  try {
    return directSchemaValueFromWit(codec, tree);
  } catch (error) {
    throw new Error(
      `${position} does not conform to the local definition: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
}

// A decoder and its enclosing observer can reject the same endpoints. Both
// boundaries must attempt cleanup, but each endpoint closes and disposes once.
const closedWireStreams = new WeakSet<object>();
const disposedWireCapabilities = new WeakSet<object>();

/** @internal Return movable cards and release unsent input, including live stream endpoints. */
export async function discardUnsentToolInput(wire: WireTypedSchemaValue): Promise<void> {
  for (const node of wire.value.valueNodes) {
    if (
      node.tag === 'permission-card-handle' &&
      node.val !== undefined &&
      restoreGuestPermissionCardHandleFromWire(PERMISSION_CARD_INTERNAL, node.val, node)
    ) {
      (node as { val: unknown }).val = undefined;
    }
  }
  try {
    await withWireValueOwnership(wire, () => {
      throw new Error('tool input was not transferred');
    });
  } catch {
    // Cleanup must not replace the preparation failure or interruption.
  }
}

/** @internal Own the wire endpoints of a typed value through final validation and conversion. */
export function withWireValueOwnership<T>(
  wire: WireTypedSchemaValue,
  decode: (lift: () => TypedSchemaValue) => T,
): T | Promise<never> {
  return withWireTreeOwnership(wire?.value, (lift) =>
    decode(() => ({ graph: schemaGraphFromWit(wire.graph), value: lift() })),
  );
}

type WireTreeRejection = (error: unknown, lifted?: SchemaValue) => never | Promise<never>;

/**
 * @internal Records the resources of a wire tree before a decoder moves them. The returned function
 * releases them and fails with its error.
 */
export function wireTreeRejection(tree: WireSchemaValueTree): WireTreeRejection {
  const resources = new Map<object, Array<{ tag: string; val: unknown }>>();
  const streams = new Set<SchemaValueStream>();
  const nodes = tree?.valueNodes;
  for (const node of Array.isArray(nodes) ? nodes : []) {
    if (
      (node?.tag === 'secret-value' ||
        node?.tag === 'quota-token-handle' ||
        node?.tag === 'permission-card-handle' ||
        node?.tag === 'stream-value') &&
      node.val !== undefined
    ) {
      const aliases = resources.get(node.val) ?? [];
      aliases.push(node);
      resources.set(node.val, aliases);
      if (node.tag === 'stream-value') streams.add(node.val);
    }
  }
  return (error, lifted) => {
    if (isDecodedToolError(error)) throw error;
    if (lifted !== undefined) relinquishSchemaValueCapabilities(lifted);
    const dispose = (): never => {
      for (const [raw, nodes] of resources) {
        for (const node of nodes) node.val = undefined;
        // A card lifted before the failure must not keep a disposed resource.
        if (nodes.some((node) => node.tag === 'permission-card-handle')) {
          detachGuestPermissionCardResource(PERMISSION_CARD_INTERNAL, raw as never);
        }
        if (disposedWireCapabilities.has(raw)) continue;
        disposedWireCapabilities.add(raw);
        try {
          (raw as { [Symbol.dispose]?: () => void })[Symbol.dispose]?.();
        } catch {
          // Preserve the decoding failure while attempting every resource disposal.
        }
      }
      throw error;
    };
    if (streams.size === 0) return dispose();
    return (async () => {
      // Start every cancellation before joining shared producer finalizers.
      await Promise.all(
        [...streams].map(async (stream) => {
          if (closedWireStreams.has(stream)) return;
          closedWireStreams.add(stream);
          try {
            const source = await unwrapSchemaValueStream(stream);
            await source[Symbol.asyncIterator]().return?.();
          } catch {
            // Preserve the decoding failure while closing every rejected endpoint.
          }
        }),
      );
      return dispose();
    })();
  };
}

const resultRejections = new WeakMap<object, WireTreeRejection>();

/** @internal Lets {@link decodeOwnedResult} release the resources of a lifted result. */
export function retainResultRejection(result: object, rejection: WireTreeRejection): void {
  resultRejections.set(result, rejection);
}

/**
 * @internal Decodes the awaited result of a remote agent. When `decode` refuses the result, releases
 * the resources that the host returned in it.
 */
export function decodeOwnedResult<Value extends SchemaValue | WireSchemaValueTree, T>(
  result: Value | undefined,
  decode: (result: Value | undefined) => T,
): T | Promise<never> {
  const reject = (error: unknown): never | Promise<never> => {
    const rejection = result && resultRejections.get(result);
    if (!rejection) throw error;
    return rejection(error, 'tag' in result ? result : undefined);
  };
  try {
    const value = decode(result);
    return value instanceof Promise ? (value.catch(reject) as T) : value;
  } catch (error) {
    return reject(error);
  }
}

/** @internal Own wire endpoints through final validation and conversion. */
export function withWireTreeOwnership<T>(
  tree: WireSchemaValueTree,
  decode: (lift: () => SchemaValue) => T,
): T | Promise<never> {
  const rejection = wireTreeRejection(tree);
  let lifted: SchemaValue | undefined;
  const reject = (error: unknown) => rejection(error, lifted);
  try {
    const value = decode(() => (lifted = schemaValueFromWit(tree)));
    return value instanceof Promise ? (value.catch(reject) as T) : value;
  } catch (error) {
    return reject(error);
  }
}

function validateWireSchema(
  expected: SchemaCodec['graph'],
  wire: WireTypedSchemaValue,
  position: string,
): void {
  preflightWitTypedSchemaValue(wire);
  if (!schemaGraphsEquivalent(schemaGraphFromWit(wire.graph), expected)) {
    throw new Error(`${position} schema does not match the local definition`);
  }
}

function decodeSchemaValue(codec: SchemaCodec, value: SchemaValue, position: string): unknown {
  if (!schemaValueConforms(codec.graph, codec.graph.root, value)) {
    throw new Error(`${position} does not conform to the local definition`);
  }
  return codec.fromValue(value);
}

function formatToolInvokeError(cause: ToolInvokeErrorCause<unknown>): string {
  switch (cause.tag) {
    case 'invalid-tool-name':
      return `invalid tool name \`${cause.val}\``;
    case 'invalid-command-path':
      return `invalid command path \`${cause.val.join(' ')}\``;
    case 'invalid-input':
      return `invalid input: ${cause.val}`;
    case 'constraint-violation':
      return `constraint violation: ${cause.val}`;
    case 'invalid-result':
      return `invalid result: ${cause.val}`;
    case 'protocol-error':
      return `protocol error: ${cause.val}`;
    case 'denied':
      return `denied: ${cause.val}`;
    case 'remote-internal-error':
      return `internal error: ${cause.val}`;
    case 'not-found':
    case 'conflict':
    case 'reentrant-call':
      return `${cause.tag}: ${cause.val}`;
    case 'remote-agent-error':
      return `remote agent error: ${cause.val.tag}`;
    case 'cancelled':
      return 'underlying invocation was cancelled';
    case 'resource-exhausted':
      return `underlying resource exhausted: ${cause.val}`;
    case 'tool': {
      const name = isImplementationObject(cause.error) ? cause.error.name : undefined;
      return typeof name === 'string'
        ? `Underlying tool returned declared error "${name}"`
        : 'Underlying tool returned a declared error';
    }
    case 'unknown-error':
      return `Underlying tool returned unknown declared error "${cause.name}"`;
  }
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Render descriptor-based help for the root or a nested command. */
export function renderHelp(
  definition: AnyToolDefinition,
  commandPath: readonly string[] = [],
): ToolHelpResult {
  const tool = getExtendedToolDefinition(definition);
  const projection = tool.projectHelp(commandPath);
  if (!projection) {
    return {
      tag: 'err',
      error: { tag: 'invalid-command-path', commandPath: [...commandPath] },
    };
  }
  return { tag: 'ok', value: renderToolHelp(tool, projection) };
}

/** Render descriptor-based help for one argument at the selected command. */
export function renderArgumentHelp(
  definition: AnyToolDefinition,
  commandPath: readonly string[],
  argumentName: string,
): ToolHelpResult {
  const tool = getExtendedToolDefinition(definition);
  const projection = tool.projectHelp(commandPath);
  if (!projection) {
    return {
      tag: 'err',
      error: { tag: 'invalid-command-path', commandPath: [...commandPath] },
    };
  }
  const argument = projection.arguments.find(
    (entry) => entry.name === argumentName || entry.aliases.includes(argumentName),
  );
  if (!argument) {
    return {
      tag: 'err',
      error: {
        tag: 'invalid-argument-name',
        commandPath: [...projection.commandPath],
        argumentName,
      },
    };
  }
  return { tag: 'ok', value: renderToolArgumentHelp(argument) };
}

function renderToolHelp(tool: ExtendedToolType, projection: ToolHelpProjection): string {
  const { command, arguments: arguments_, subcommands } = projection;
  const lines = [
    `Usage: ${[tool.toolName, ...projection.commandPath].join(' ')}`,
    '',
    command.doc.summary,
    command.doc.description,
  ];
  appendAliases(lines, command.aliases);
  appendExamples(lines, command.doc, '');
  appendArgumentSection(
    lines,
    'Globals',
    arguments_.filter((entry) => entry.kind === 'global-option' || entry.kind === 'global-flag'),
  );
  appendArgumentSection(
    lines,
    'Positionals',
    arguments_.filter((entry) => entry.kind === 'positional'),
  );
  appendArgumentSection(
    lines,
    'Tail',
    arguments_.filter((entry) => entry.kind === 'tail'),
  );
  appendArgumentSection(
    lines,
    'Options',
    arguments_.filter((entry) => entry.kind === 'option'),
  );
  appendArgumentSection(
    lines,
    'Flags',
    arguments_.filter((entry) => entry.kind === 'flag'),
  );
  if (subcommands.length > 0) {
    lines.push('', 'Subcommands:');
    subcommands.forEach((entry) => {
      const aliases = entry.aliases.length > 0 ? ` (aliases: ${entry.aliases.join(', ')})` : '';
      lines.push(`  ${entry.name}${aliases}\t${entry.doc.summary}`);
    });
  }
  const body = command.body;
  if (body) {
    if (body.stdin) appendStreamHelp(lines, 'Stdin', body.stdin);
    if (body.stdout) appendStreamHelp(lines, 'Stdout', body.stdout);
    if (body.stderr) appendStreamHelp(lines, 'Stderr', body.stderr);
    if (body.result) appendResultHelp(lines, body.result);
    if (body.errors.length > 0) appendErrorHelp(lines, body.errors);
    if (body.annotations) appendAnnotationHelp(lines, body.annotations);
  }
  return `${lines.join('\n')}\n`;
}

function renderToolArgumentHelp(argument: ToolHelpArgument): string {
  const global = argument.kind === 'global-option' || argument.kind === 'global-flag';
  const type =
    argument.kind === 'global-option' || argument.kind === 'option'
      ? 'option'
      : argument.kind === 'global-flag' || argument.kind === 'flag'
        ? 'flag'
        : argument.kind === 'tail'
          ? 'tail positional'
          : 'positional';
  const required = type === 'positional' && argument.required ? ', required' : '';
  const globalSuffix = global ? ', global' : '';
  const lines = [
    `${argumentDisplayName(argument)} (${type}${required}${globalSuffix})`,
    argument.doc.summary,
    argument.doc.description,
  ];
  const aliases = [
    ...argument.aliases.map((alias) => `--${alias}`),
    ...(argument.short ? [`-${argument.short}`] : []),
  ];
  appendAliases(lines, aliases);
  if (argument.valueName) lines.push(`Value: ${argument.valueName}`);
  if (argument.required !== undefined) lines.push(`Required: ${String(argument.required)}`);
  if (argument.default) lines.push(`Default: ${formatDefaultValue(argument.default)}`);
  if (argument.flagDefault !== undefined) {
    lines.push(`Default: ${String(argument.flagDefault)}`);
  }
  if (argument.envVar) lines.push(`Environment: ${argument.envVar}`);
  if (argument.min !== undefined) lines.push(`Minimum occurrences: ${argument.min}`);
  if (argument.max !== undefined) lines.push(`Maximum occurrences: ${argument.max}`);
  if (argument.separator !== undefined) lines.push(`Separator: ${argument.separator}`);
  if (argument.verbatim) lines.push('Verbatim: true');
  if (argument.negatable) lines.push('Negatable: true');
  if (argument.countMax !== undefined) lines.push(`Maximum count: ${argument.countMax}`);
  if (argument.acceptsStdio) lines.push('Accepts standard input: true');
  appendExamples(lines, argument.doc, '');
  return `${lines.join('\n')}\n`;
}

function appendArgumentSection(
  lines: string[],
  title: string,
  arguments_: readonly ToolHelpArgument[],
): void {
  if (arguments_.length === 0) return;
  lines.push('', `${title}:`);
  arguments_.forEach((argument) => {
    const details = argumentSummaryDetails(argument);
    lines.push(
      `  ${argumentDisplayName(argument)}${details.length > 0 ? ` [${details.join('; ')}]` : ''}\t${argument.doc.summary}`,
    );
  });
}

function argumentDisplayName(argument: ToolHelpArgument): string {
  if (argument.kind === 'positional') {
    return `${argument.name}${argument.valueName ? ` <${argument.valueName}>` : ''}`;
  }
  if (argument.kind === 'tail') {
    return `${argument.name}...${argument.valueName ? ` <${argument.valueName}>...` : ''}`;
  }
  const surfaces = [
    `--${argument.name}`,
    ...argument.aliases.map((alias) => `--${alias}`),
    ...(argument.short ? [`-${argument.short}`] : []),
  ];
  return `${surfaces.join(', ')}${argument.valueName ? ` <${argument.valueName}>` : ''}`;
}

function argumentSummaryDetails(argument: ToolHelpArgument): string[] {
  const details: string[] = [];
  if (argument.required !== undefined) details.push(argument.required ? 'required' : 'optional');
  if (argument.default) details.push(`default: ${formatDefaultValue(argument.default)}`);
  if (argument.flagDefault !== undefined) details.push(`default: ${String(argument.flagDefault)}`);
  if (argument.envVar) details.push(`env: ${argument.envVar}`);
  if (argument.acceptsStdio) details.push('accepts stdio');
  if (argument.min !== undefined) details.push(`min: ${argument.min}`);
  if (argument.max !== undefined) details.push(`max: ${argument.max}`);
  if (argument.separator !== undefined) details.push(`separator: ${argument.separator}`);
  if (argument.verbatim) details.push('verbatim');
  if (argument.negatable) details.push('negatable');
  if (argument.countMax !== undefined) details.push(`max count: ${argument.countMax}`);
  return details;
}

function appendAliases(lines: string[], aliases: readonly string[]): void {
  if (aliases.length > 0) lines.push(`Aliases: ${aliases.join(', ')}`);
}

function appendExamples(lines: string[], doc: Doc, indent: string): void {
  if (doc.examples.length === 0) return;
  lines.push(`${indent}Examples:`);
  doc.examples.forEach((example) => {
    lines.push(`${indent}  ${example.title}:`);
    example.body.split('\n').forEach((line) => lines.push(`${indent}    ${line}`));
  });
}

function appendStreamHelp(lines: string[], title: string, stream: StreamSpec): void {
  const details = [stream.required ? 'required' : 'optional'];
  if (stream.mime.length > 0) details.push(`MIME: ${stream.mime.join(', ')}`);
  lines.push('', `${title}:`, `  ${details.join('; ')}\t${stream.doc.summary}`);
  appendIndentedDoc(lines, stream.doc);
}

function appendResultHelp(lines: string[], result: ExtendedResultSpec): void {
  lines.push('', 'Result:', `  ${result.doc.summary}`);
  appendIndentedDoc(lines, result.doc);
  lines.push(
    `  Formatters: ${result.formatters
      .map((formatter) =>
        formatter.name === result.defaultFormatter ? `${formatter.name} (default)` : formatter.name,
      )
      .join(', ')}`,
  );
  result.formatters.forEach((formatter) => {
    if (formatter.doc.summary || formatter.doc.description || formatter.doc.examples.length > 0) {
      lines.push(`    ${formatter.name}\t${formatter.doc.summary}`);
      if (formatter.doc.description) lines.push(`      ${formatter.doc.description}`);
      appendExamples(lines, formatter.doc, '      ');
    }
  });
}

function appendErrorHelp(lines: string[], errors: readonly ExtendedErrorCase[]): void {
  lines.push('', 'Errors:');
  errors.forEach((error) => {
    const details = [error.kind, `exit: ${error.exitCode}`];
    if (error.payloadCodec) details.push('payload');
    lines.push(`  ${error.name} [${details.join('; ')}]\t${error.doc.summary}`);
    appendIndentedDoc(lines, error.doc);
  });
}

function appendAnnotationHelp(lines: string[], annotations: CommandAnnotations): void {
  lines.push(
    '',
    'Annotations:',
    `  read-only: ${String(annotations.readOnly)}`,
    `  destructive: ${String(annotations.destructive)}`,
    `  idempotent: ${String(annotations.idempotent)}`,
    `  open-world: ${String(annotations.openWorld)}`,
  );
  if (annotations.cacheTtlNanos !== undefined) {
    lines.push(`  cache-ttl: ${annotations.cacheTtlNanos}ns`);
  }
}

function appendIndentedDoc(lines: string[], doc: Doc): void {
  if (doc.description) lines.push(`    ${doc.description}`);
  appendExamples(lines, doc, '    ');
}

function formatDefaultValue(value: NonNullable<ToolHelpArgument['default']>): string {
  const parsed = parseSourceValue(value.codec, value.value);
  return formatHelpValue(parsed.tag === 'valid' ? parsed.value : value.value);
}

function formatHelpValue(
  value: unknown,
  ancestors: Set<object> = new Set(),
  nested = false,
): string {
  if (typeof value === 'string') return nested ? JSON.stringify(value) : value;
  if (typeof value === 'number') return Object.is(value, -0) ? '-0' : String(value);
  if (typeof value === 'bigint') return value.toString();
  if (typeof value === 'boolean' || value === null || value === undefined) return String(value);
  if (typeof value !== 'object') return String(value);
  if (ancestors.has(value)) return '[Circular]';
  if (value instanceof Uint8Array) return `[${Array.from(value).join(', ')}]`;
  if (value instanceof Date) return value.toISOString();

  ancestors.add(value);
  try {
    if (Array.isArray(value)) {
      return `[${value.map((entry) => formatHelpValue(entry, ancestors, true)).join(', ')}]`;
    }
    if (value instanceof Map) {
      return `{${Array.from(
        value,
        ([key, entry]) =>
          `${formatHelpValue(key, ancestors, true)}: ${formatHelpValue(entry, ancestors, true)}`,
      ).join(', ')}}`;
    }
    return `{${Object.entries(value)
      .map(([key, entry]) => `${JSON.stringify(key)}: ${formatHelpValue(entry, ancestors, true)}`)
      .join(', ')}}`;
  } finally {
    ancestors.delete(value);
  }
}

function bindToolImplementation(
  tool: ExtendedToolType,
  implementation: object,
  subtreeForwards: readonly SubtreeForward[],
): ExtendedToolRuntime {
  if (!isImplementationObject(implementation)) {
    throw new Error(`tool "${tool.toolName}" implementation must be an object`);
  }

  const bindings: ExtendedToolRuntime['bindings'][number][] = [];

  const visit = (
    node: ExtendedCommandNode,
    commandPath: readonly string[],
    nodeImplementation: unknown,
    nodeReceiver: object | undefined,
    root: boolean,
  ): void => {
    const commandName = [tool.toolName, ...commandPath].join(' ');
    let childrenImplementation: Record<PropertyKey, unknown> | undefined;
    let handler: unknown;
    let receiver = nodeReceiver;

    if (root) {
      childrenImplementation = implementation;
      handler = node.body ? getImplementationProperty(implementation, node.name).value : undefined;
      receiver = implementation;
    } else if (node.body && node.subcommands.length === 0) {
      handler = nodeImplementation;
    } else {
      if (!isNestedCommandImplementation(nodeImplementation)) {
        throw new Error(
          `tool command "${commandName}" implementation must be created with command(...)`,
        );
      }
      childrenImplementation = nodeImplementation;
      handler = nodeImplementation[COMMAND_IMPLEMENTATION].body;
      receiver = nodeImplementation[COMMAND_IMPLEMENTATION].receiver;
    }

    if (node.body) {
      if (typeof handler !== 'function') {
        throw new Error(`tool command "${commandName}" implementation must be a function`);
      }
      bindings.push({
        commandPath: [...commandPath],
        handler: handler as ExtendedToolRuntime['bindings'][number]['handler'],
        receiver,
      });
    } else if (handler !== undefined) {
      throw new Error(`tool dispatcher "${commandName}" cannot have a body implementation`);
    }

    for (const child of node.subcommands) {
      const childPath = [...commandPath, child.name];
      if (subtreeForwards.some((forward) => pathsEqual(forward.pathPrefix, childPath))) {
        continue;
      }
      const childImplementation = childrenImplementation
        ? getImplementationProperty(childrenImplementation, child.name)
        : { found: false as const, value: undefined };
      if (!childImplementation.found) {
        throw new Error(`missing implementation for tool command "${commandName} ${child.name}"`);
      }
      visit(child, childPath, childImplementation.value, childImplementation.receiver, false);
    }
  };

  visit(tool.root, [], implementation, implementation, true);
  return {
    bindings,
    subtreeForwards: subtreeForwards.map((forward) => ({
      ...forward,
      pathPrefix: [...forward.pathPrefix],
    })),
  };
}

function pathsEqual(left: readonly string[], right: readonly string[]): boolean {
  return left.length === right.length && left.every((segment, index) => segment === right[index]);
}

function isImplementationObject(value: unknown): value is Record<PropertyKey, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function getImplementationProperty(
  implementation: Record<PropertyKey, unknown>,
  name: PropertyKey,
): { readonly found: boolean; readonly value: unknown; readonly receiver?: object } {
  const receiver = isNestedCommandImplementation(implementation)
    ? implementation[COMMAND_IMPLEMENTATION].receiver
    : implementation;
  let current: object | null = receiver;
  while (current !== null && current !== Object.prototype) {
    if (hasOwn(current, name)) {
      return {
        found: true,
        value: Reflect.get(receiver, name, receiver),
        receiver,
      };
    }
    current = Object.getPrototypeOf(current) as object | null;
  }
  return { found: false, value: undefined };
}

function isNestedCommandImplementation(value: unknown): value is Record<PropertyKey, unknown> & {
  readonly [COMMAND_IMPLEMENTATION]: { readonly body: unknown; readonly receiver: object };
} {
  if (!isImplementationObject(value) || !(COMMAND_IMPLEMENTATION in value)) return false;
  const marker = value[COMMAND_IMPLEMENTATION];
  return (
    isImplementationObject(marker) &&
    hasOwn(marker, 'body') &&
    hasOwn(marker, 'receiver') &&
    (typeof marker.receiver === 'object' || typeof marker.receiver === 'function') &&
    marker.receiver !== null
  );
}

function emptyCommand(name: string): ExtendedCommandNode {
  return {
    name,
    aliases: [],
    doc: emptyDoc(),
    globals: emptyGlobals(),
    subcommands: [],
  };
}

function normalizeDoc(input?: DocInput): Doc {
  if (typeof input === 'string') return { summary: input, description: '', examples: [] };
  return {
    summary: input?.summary ?? '',
    description: input?.description ?? '',
    examples: input?.examples ? input.examples.map((example) => ({ ...example })) : [],
  };
}

function normalizeMiddlewareMetadata(options: ToolMiddlewareMetadataOptions<string>): {
  readonly name: string;
  readonly version: string;
  readonly aliases: readonly string[];
  readonly doc: Doc;
  readonly skipOnCacheHit: boolean;
} {
  if (typeof options.name !== 'string') {
    throw new Error('tool middleware name must be a string');
  }
  validateToolIdentifier('tool middleware name', options.name);
  const version = options.version ?? '0.0.0';
  if (typeof version !== 'string') {
    throw new Error(`tool middleware "${options.name}" version must be a string`);
  }
  const skipOnCacheHit = options.skipOnCacheHit ?? false;
  if (typeof skipOnCacheHit !== 'boolean') {
    throw new Error(`tool middleware "${options.name}" skipOnCacheHit must be a boolean`);
  }

  if (options.aliases !== undefined && !Array.isArray(options.aliases)) {
    throw new Error(`tool middleware "${options.name}" aliases must be an array`);
  }
  const aliases = options.aliases ? [...options.aliases] : [];
  const names = new Set([options.name]);
  aliases.forEach((alias) => {
    if (typeof alias !== 'string') {
      throw new Error(`tool middleware "${options.name}" aliases must contain only strings`);
    }
    validateToolIdentifier('tool middleware alias', alias);
    if (names.has(alias)) {
      throw new Error(`duplicate tool middleware name or alias: ${alias}`);
    }
    names.add(alias);
  });

  const input = options.doc;
  if (input !== undefined && typeof input !== 'string' && !isImplementationObject(input)) {
    throw new Error(`tool middleware "${options.name}" doc must be a string or object`);
  }
  if (typeof input === 'object' && input !== null) {
    if (input.summary !== undefined && typeof input.summary !== 'string') {
      throw new Error(`tool middleware "${options.name}" doc summary must be a string`);
    }
    if (input.description !== undefined && typeof input.description !== 'string') {
      throw new Error(`tool middleware "${options.name}" doc description must be a string`);
    }
    if (input.examples !== undefined && !Array.isArray(input.examples)) {
      throw new Error(`tool middleware "${options.name}" doc examples must be an array`);
    }
    input.examples?.forEach((example) => {
      if (
        !isImplementationObject(example) ||
        typeof example.title !== 'string' ||
        typeof example.body !== 'string'
      ) {
        throw new Error(
          `tool middleware "${options.name}" doc examples require string title and body`,
        );
      }
    });
  }

  return { name: options.name, version, aliases, doc: normalizeDoc(input), skipOnCacheHit };
}

function normalizeAnnotations(input: CommandAnnotationsOptions): CommandAnnotations {
  const readOnly = input.readOnly ?? false;
  return {
    readOnly: readOnly !== false,
    destructive: input.destructive ?? true,
    idempotent: input.idempotent ?? false,
    openWorld: input.openWorld ?? true,
    ...(typeof readOnly === 'object' && readOnly.cache !== undefined
      ? { cacheTtlNanos: readOnly.cache.ttlNanos }
      : {}),
  };
}

function normalizeFormatter(input: FormatterInput): Formatter {
  return typeof input === 'string'
    ? { name: input, doc: emptyDoc() }
    : { name: input.name, doc: normalizeDoc(input.doc) };
}

function buildStream(options: StreamOptions): StreamSpec {
  return {
    doc: normalizeDoc(options.doc),
    mime: options.mime ? [...options.mime] : [],
    required: options.required ?? false,
  };
}

function buildOption<Schema extends StandardSchemaV1>(
  name: string,
  schema: Schema,
  options: SurfaceOptions & {
    readonly valueName?: string;
    readonly required?: boolean;
    readonly default?: unknown;
    readonly repeatable?: RepeatableMode;
    readonly delim?: string;
    readonly optionalScalar?: boolean;
    readonly duplicateKeyPolicy?: DuplicateKeyPolicy;
  } = {},
): ExtendedOptionSpec {
  const codec = compileToolSchema(schema, `option --${name}`);
  if (hasOwn(options, 'default')) assertNotLiveValue(options.default);
  const shape = buildOptionShape(codec, options);
  const collectedCodec = shape.tag === 'repeatable-list' ? listCodec(codec) : codec;
  return {
    long: name,
    short: options.short,
    aliases: options.aliases ? [...options.aliases] : [],
    doc: normalizeDoc(options.doc),
    valueName: options.valueName,
    shape,
    default: hasOwn(options, 'default') ? codecValue(collectedCodec, options.default) : undefined,
    required: options.required ?? false,
    envVar: options.env,
  };
}

function buildOptionShape(
  codec: SchemaCodec,
  options: {
    readonly repeatable?: RepeatableMode;
    readonly delim?: string;
    readonly optionalScalar?: boolean;
    readonly duplicateKeyPolicy?: DuplicateKeyPolicy;
  },
): ExtendedOptionShape {
  if (options.repeatable) {
    const repetition = buildRepetition({
      repeatable: options.repeatable,
      delim: options.delim,
    });
    if (codec.mapValue) {
      return {
        tag: 'repeatable-map',
        repetition,
        mapCodec: codec,
        valueCodec: codec.mapValue,
        duplicateKeyPolicy: options.duplicateKeyPolicy ?? 'reject',
      };
    }
    return { tag: 'repeatable-list', repetition, itemCodec: codec };
  }
  return options.optionalScalar ? { tag: 'optional-scalar', codec } : { tag: 'scalar', codec };
}

function buildRepetition(options: {
  readonly repeatable: RepeatableMode;
  readonly delim?: string;
}): Repetition {
  if (options.repeatable === 'repeated') return { tag: 'repeated' };
  if (options.delim === undefined) {
    toolBuildError(
      'invalid-metadata-value',
      `${options.repeatable} repeatable options require a delimiter`,
    );
  }
  return { tag: options.repeatable, val: options.delim };
}

function buildFlag(name: string, options: FlagOptions | GlobalCountFlagOptions = {}) {
  return {
    long: name,
    short: options.short,
    aliases: options.aliases ? [...options.aliases] : [],
    doc: normalizeDoc(options.doc),
    shape:
      options.kind === 'count-flag'
        ? ({ tag: 'count-flag', val: options.max } as const)
        : ({
            tag: 'bool-flag',
            val: {
              default_: options.default ?? false,
              negatable: options.negatable ?? false,
            },
          } as const),
    envVar: options.env,
  };
}

function isStandardSchema(value: unknown): value is StandardSchemaV1 {
  return (
    (typeof value === 'object' || typeof value === 'function') &&
    value !== null &&
    '~standard' in value
  );
}

function compileToolSchema(schema: unknown, position: string): SchemaCodec {
  try {
    return compileSchema(schema);
  } catch (error) {
    if (error instanceof SchemaCompilationError) {
      const first = error.errors[0];
      toolBuildError(schemaErrorCode(first), `schema at ${position}: ${first.message}`);
    }
    throw error;
  }
}

function hasOwn(value: object | undefined, key: PropertyKey): boolean {
  return value !== undefined && Object.prototype.hasOwnProperty.call(value, key);
}

function camelCase(name: string): string {
  return name.replace(/-([a-z0-9])/g, (_, char: string) => char.toUpperCase());
}

function validateTypeScriptProjection(tool: ExtendedToolType): void {
  const visit = (commandNode: ExtendedCommandNode): void => {
    if (commandNode.body) {
      const projected = new Map<string, string>();
      tool.canonicalInputFields(commandNode).forEach((field) => {
        const key = camelCase(field.name);
        if (commandNode.body?.stdin && key === 'stdin') {
          toolBuildError(
            'duplicate-name',
            `tool argument "${field.name}" conflicts with the TypeScript stdin stream field`,
          );
        }
        const previous = projected.get(key);
        if (previous !== undefined) {
          toolBuildError(
            'duplicate-name',
            `tool arguments "${previous}" and "${field.name}" both project to TypeScript key "${key}"`,
          );
        }
        projected.set(key, field.name);
      });
    }
    commandNode.subcommands.forEach(visit);
  };
  if (tool.root.body && tool.root.subcommands.some((child) => child.name === tool.root.name)) {
    toolBuildError(
      'duplicate-name',
      `root body and subcommand both use implementation key "${tool.root.name}"`,
    );
  }
  visit(tool.root);
}
