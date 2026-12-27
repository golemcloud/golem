// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

import type * as WitTypes from 'golem:core/types@2.0.0';
import type { UnstructuredBinary as SdkUnstructuredBinary } from '../newTypes/binaryInput';
import type { UnstructuredText as SdkUnstructuredText } from '../newTypes/textInput';

export type * from '../internal/schema-model/model';
export type { JsonValue } from '../schema/ref';
export { assertJsonValue, parseJsonValue, stringifyJsonValue } from '../internal/schema-model/json';
export {
  t,
  v,
  field,
  variantCase,
  schemaType,
  emptyMetadata,
} from '../internal/schema-model/model';
export {
  schemaGraphFromWit,
  schemaGraphToWit,
  schemaValueFromWit,
  schemaValueToWit,
  typedSchemaValueFromWit,
  typedSchemaValueToWit,
} from '../internal/schema-model/wit';
export { Uuid } from '../uuid';
export { Datetime } from '../datetime';
export { Result } from '../host/result';
export { UnstructuredText } from '../newTypes/textInput';
export { UnstructuredBinary } from '../newTypes/binaryInput';
export type UnstructuredTextType<LC extends string[] = []> = SdkUnstructuredText<LC>;
export type UnstructuredBinaryType<MT extends string[] | string = string> =
  SdkUnstructuredBinary<MT>;
export * from './schema';
export * from './agent';
export * from './tool';
export { AgentStream, agentStreamToHandle, agentStreamFromHandle } from '../schema/agentStream';
export type { SchemaCodec } from '../schema/codec';
export { withNativeStreamScope, ownSchemaValueStreams } from '../internal/schema-model/streamScope';
export { throwIfAborted } from '../internal/pollableUtils';
export { withCapabilityAdoptionTransaction } from '../internal/schema-model/capabilityTransaction';
export { SchemaValueWriter } from '../schema/codec';
export type SchemaValueTree = WitTypes.SchemaValueTree;
export type {
  RemoteAgentError as RemoteActorError,
  AgentConfigEntry as ActorConfigEntry,
  RemoteAgentHandle as RemoteActorHandle,
  RemoteAgentHandleView as RemoteActorHandleView,
  RemoteAgentCreateOptions as RemoteActorCreateOptions,
} from './agent';
export {
  wireRemoteAgent as wireRemoteActor,
  upsertRemoteAgent as upsertRemoteActor,
  createRemoteAgent as createRemoteActor,
  getRemoteAgentById as getRemoteActorById,
  selfAgentTypeName as selfActorTypeName,
  bindSelfRemoteAgent as bindSelfRemoteActor,
} from './agent';
export {
  AgentStream as ActorStream,
  agentStreamToHandle as actorStreamToHandle,
  agentStreamFromHandle as actorStreamFromHandle,
} from '../schema/agentStream';
export type {
  ToolError as FunctionError,
  ToolInvocationResult as FunctionInvocationResult,
  RawToolInvocation as RawFunctionInvocation,
  ToolClientTransport as FunctionClientTransport,
  ToolClientRuntime as FunctionClientRuntime,
  ToolRuntimeError as FunctionRuntimeError,
  CollectedToolInvocation as CollectedFunctionInvocation,
  SettledToolResult as SettledFunctionResult,
  StartedToolInvocation as StartedFunctionInvocation,
  ToolInputStream as FunctionInputStream,
} from './tool';
export {
  createToolClientTransport as createFunctionClientTransport,
  createToolClientRuntime as createFunctionClientRuntime,
  ToolResultDecoder as FunctionResultDecoder,
  splitToolRpcError as splitFunctionRpcError,
  ToolStreamError as FunctionStreamError,
  mapSettledToolResult as mapSettledFunctionResult,
  resultFromSettledToolResult as resultFromSettledFunctionResult,
  settleToolResult as settleFunctionResult,
  startedToolInvocation as startedFunctionInvocation,
} from './tool';
