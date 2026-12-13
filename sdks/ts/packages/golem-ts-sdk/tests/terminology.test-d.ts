import {
  defineAgent,
  defineActor,
  defineActorClient,
  ParsedAgentId,
  ParsedActorId,
  AgentStream,
  ActorStream,
  FunctionInvokeError,
  ToolInvokeError,
  type ActorSpec,
  type AgentSpec,
  type FunctionDefinition,
  type ToolDefinition,
  type ActorId,
  type AgentId,
  type ActorMetadata,
  type AgentMetadata,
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
const identityConstructor: typeof ParsedAgentId = ParsedActorId;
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
definition.actorId({ key: 'value' });
definition.agentId({ key: 'value' });
// @ts-expect-error Preserve the original ID schema.
definition.actorId({ key: 1 });
const ephemeral = defineActorClient({
  name: 'EphemeralSynonymTypeChecks',
  mode: 'ephemeral',
  id: { key: z.string() },
  methods: {},
});
// @ts-expect-error Ephemeral identities still require a phantom ID.
ephemeral.actorId({ key: 'value' });
const actorIdentity: typeof ephemeral.agentId = ephemeral.actorId;

void [
  oldSpec,
  oldDefinition,
  oldId,
  oldMetadata,
  identityConstructor,
  streamConstructor,
  reflectionConstructor,
  errorConstructor,
  middlewareConstructor,
  oldAuthoring,
  actorIdentity,
];
