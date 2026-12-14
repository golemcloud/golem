import {
  defineAgentClient,
  ParsedAgentId,
  bridge,
  reflection,
  type ReflectedAgentClientFactory,
  type PhantomClientDetails,
  type PhantomClientDetailsView,
  type ReflectedPhantomClient,
  type ReflectedPhantomClientView,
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
  oldRemote,
  phantomView,
  reflectedView,
  dynamicView,
  remoteView,
  phantomAlias,
  dynamicAlias,
  remoteAlias,
  fallibleAlias,
];
