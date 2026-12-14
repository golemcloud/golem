import {
  defineAgent,
  defineAgentClient,
  defineActorClient,
  ParsedAgentId,
  bridge,
  reflection,
  type AgentDefinition,
  type FullAgentClientDefinition,
  type ReflectedAgentClientFactory,
  type PhantomClientDetails,
  type PhantomClientDetailsView,
  type ReflectedPhantomClient,
  type ReflectedPhantomClientView,
  type RemoteClientFactory,
  type RemoteClientFactoryView,
} from '../dist/index.mjs';

declare const identity: ParsedAgentId;
declare const reflected: ReflectedPhantomClient;
const oldReflected: ReflectedPhantomClient = {
  agentId: identity,
  client: reflected.client,
  phantomId: reflected.phantomId,
};
const oldPhantom: PhantomClientDetails<{}> = {
  agentId: identity,
  client: {},
  phantomId: reflected.phantomId,
};
declare const originalFactory: RemoteClientFactory<{}, {}, {}>;
const adaptedFactory: RemoteClientFactory<{}, {}, {}> = {
  ...originalFactory,
  newPhantom: () => oldPhantom,
};
declare const originalDefinition: FullAgentClientDefinition<{}, {}>;
const adaptedDefinition: FullAgentClientDefinition<{}, {}> = {
  ...originalDefinition,
  client: adaptedFactory,
};
declare const originalAgent: AgentDefinition<{}, {}>;
const adaptedAgent: AgentDefinition<{}, {}> = {
  ...originalAgent,
  client: adaptedFactory,
};
// @ts-expect-error Caller-created factories need not return SDK aliases.
const factoryView: RemoteClientFactoryView<{}, {}> = adaptedFactory;
const oldDynamic: reflection.DynamicAgentClientSurface = {
  agentId: identity,
  method: identity.dynamicClient().method,
};
declare const remoteMembers: Omit<bridge.RemoteAgentHandle, 'agentId' | 'actorId'>;
const oldRemote: bridge.RemoteAgentHandle = { agentId: 'id', ...remoteMembers };
// @ts-expect-error Caller-created records need not contain SDK aliases.
const phantomView: PhantomClientDetailsView<{}> = oldPhantom;
// @ts-expect-error Caller-created records need not contain SDK aliases.
const reflectedView: ReflectedPhantomClientView = oldReflected;
// @ts-expect-error Caller-created records need not contain SDK aliases.
const dynamicView: reflection.DynamicAgentClientView = oldDynamic;
// @ts-expect-error Caller-created records need not contain SDK aliases.
const remoteView: bridge.RemoteAgentHandleView = oldRemote;

const definition = defineAgentClient({ name: 'Views', id: {}, methods: {} });
const phantomAlias: ParsedAgentId = definition.client.newPhantom({}).actorId;
const actorDefinition = defineActorClient({ name: 'Views', id: {}, methods: {} });
const actorPhantomAlias: ParsedAgentId = actorDefinition.client.newPhantom({}).actorId;
const agent = defineAgent({ name: 'Views', id: {}, methods: {} });
const agentPhantomAlias: ParsedAgentId = agent.client.newPhantom({}).actorId;
const dynamicAlias: ParsedAgentId = identity.dynamicClient().actorId;
const remoteAlias: string = bridge.resolveRemoteAgent('Views', bridge.v.record([])).actorId;
const fallibleAlias: string = bridge.resolveRemoteAgentFallibly(
  'Views',
  bridge.v.record([]),
).actorId;
declare const factory: ReflectedAgentClientFactory;
for (const result of [factory.newPhantom({}), factory.newPhantomValue(bridge.v.record([]))]) {
  if ('client' in result) {
    const alias: ParsedAgentId = result.actorId;
    // @ts-expect-error The SDK-produced alias retains the identity type.
    const invalid: number = result.actorId;
    void [alias, invalid];
  }
}
void [
  adaptedDefinition,
  adaptedAgent,
  factoryView,
  oldRemote,
  phantomView,
  reflectedView,
  dynamicView,
  remoteView,
  phantomAlias,
  actorPhantomAlias,
  agentPhantomAlias,
  dynamicAlias,
  remoteAlias,
  fallibleAlias,
];
