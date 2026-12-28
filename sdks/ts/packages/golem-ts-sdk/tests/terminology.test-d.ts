import {
  defineAgent,
  defineActor,
  AgentId,
  ActorId,
  AgentPrincipal,
  ActorPrincipal,
  ToolPrincipal,
  FunctionPrincipal,
  AgentStream,
  ActorStream,
  FunctionInvokeError,
  ToolInvokeError,
  type ActorSpec,
  type AgentSpec,
  type FunctionDefinition,
  type ToolDefinition,
  type ActorMetadata,
  type AgentMetadata,
  type AgentDefinition,
  type AgentImplementation,
  type SnapshotRestoreContext,
  type SnapshotRestoreContextView,
  type StandardSchemaV1,
} from '../dist/index.mjs';
import { FunctionInvokeError as MiddlewareError } from '../dist/middleware.mjs';
import { ActorType, AgentType } from '../dist/reflection.mjs';
import { z } from 'zod';

declare const actorSpec: ActorSpec<{}, {}>;
const oldSpec: AgentSpec<{}, {}> = actorSpec;
declare const functionDefinition: FunctionDefinition<'example'>;
const oldDefinition: ToolDefinition<'example'> = functionDefinition;
declare const actorId: ActorId;
const oldId: AgentId = actorId;
declare const metadata: ActorMetadata;
const oldMetadata: AgentMetadata = metadata;
const identityConstructor: typeof AgentId = ActorId;
const actorPrincipalConstructor: typeof AgentPrincipal = ActorPrincipal;
const functionPrincipalConstructor: typeof ToolPrincipal = FunctionPrincipal;
declare const principal: ActorPrincipal;
const principalActorId: AgentId = principal.actorId;
const streamConstructor: typeof AgentStream = ActorStream;
const reflectionConstructor: typeof AgentType = ActorType;
const errorConstructor: typeof ToolInvokeError = FunctionInvokeError;
const middlewareConstructor: typeof ToolInvokeError = MiddlewareError;
const oldAuthoring: typeof defineAgent = defineActor;

const definition = defineActor({
  name: 'SynonymTypeChecks',
  id: { key: z.string() },
  methods: {},
});
const actorDefinition: AgentDefinition<{ key: z.ZodString }, {}> = definition;

declare const snapshotContext: SnapshotRestoreContext<{}>;
const oldSnapshotContext: SnapshotRestoreContext<{}> = {
  id: {},
  caller: snapshotContext.caller,
  signal: snapshotContext.signal,
  agentId: snapshotContext.agentId,
  config: {},
};
declare const implementation: AgentImplementation<{}, {}, {}, object, true>;
implementation.snapshot?.load?.(new Uint8Array(), oldSnapshotContext);
// @ts-expect-error Caller-created contexts do not guarantee SDK-produced aliases.
const snapshotView: SnapshotRestoreContextView<{}> = oldSnapshotContext;
declare const snapshotDefinition: AgentDefinition<{}, {}, {}, StandardSchemaV1, 'durable', true>;
snapshotDefinition.implement(implementation);
snapshotDefinition.implement({
  init: () => ({}),
  methods: {},
  snapshot: {
    load(_bytes, context) {
      const view: SnapshotRestoreContextView<{}> = context;
      const identity: ActorId = context.actorId;
      // @ts-expect-error The callback alias must retain its identity type.
      const invalid: number = context.actorId;
      void [view, identity, invalid];
      return {};
    },
  },
});

declare const multipartImplementation: AgentImplementation<{}, {}, {}, object, z.ZodString>;
multipartImplementation.snapshot.load({ state: 'saved', parts: new Map() }, oldSnapshotContext);
declare const multipartDefinition: AgentDefinition<
  {},
  {},
  {},
  StandardSchemaV1,
  'durable',
  z.ZodString
>;
multipartDefinition.implement(multipartImplementation);
multipartDefinition.implement({
  init: () => ({}),
  methods: {},
  snapshot: {
    save: () => ({ state: 'saved', parts: new Map() }),
    load(saved, context) {
      const state: string = saved.state;
      const view: SnapshotRestoreContextView<{}> = context;
      void [state, view];
      return {};
    },
  },
});

void [
  oldSpec,
  oldDefinition,
  oldId,
  oldMetadata,
  identityConstructor,
  actorPrincipalConstructor,
  functionPrincipalConstructor,
  principalActorId,
  streamConstructor,
  reflectionConstructor,
  errorConstructor,
  middlewareConstructor,
  oldAuthoring,
  actorDefinition,
  snapshotView,
];
