import {
  AgentId,
  DynamicAgentClient,
  bridge,
  reflection,
  type ReflectedAgentClient,
} from '../dist/index.mjs';

declare const identity: AgentId;
declare const dynamic: DynamicAgentClient;
const oldDynamic: reflection.DynamicAgentClientSurface = {
  agentId: identity,
  method: dynamic.method,
};
declare const remoteMembers: Omit<bridge.RemoteAgentHandle, 'agentId' | 'actorId'>;
const oldRemote: bridge.RemoteAgentHandle = {
  agentId: () => Promise.resolve(identity),
  ...remoteMembers,
};
// @ts-expect-error Caller-created records need not contain SDK aliases.
const dynamicView: reflection.DynamicAgentClientView = oldDynamic;
// @ts-expect-error Caller-created records need not contain SDK aliases.
const remoteView: bridge.RemoteAgentHandleView = oldRemote;

const dynamicAlias: Promise<AgentId> = DynamicAgentClient.getById(identity).then(
  (client) => client.actorId,
);
const dynamicViewAlias: Promise<reflection.DynamicAgentClientView> =
  DynamicAgentClient.getById(identity);
const remoteAlias: Promise<AgentId> = bridge
  .upsertRemoteAgent('Views', bridge.v.record([]))
  .then((remote) => remote.actorId());
const remoteByIdAlias: Promise<AgentId> = bridge
  .getRemoteAgentById('Views', identity)
  .then((remote) => remote.actorId());
const createdAlias: Promise<AgentId> = bridge
  .createRemoteAgent('Views', bridge.v.record([]))
  .then((remote) => remote.actorId());
declare const reflected: ReflectedAgentClient;
const reflectedAlias: Promise<AgentId> = reflected.actorId();
// @ts-expect-error The SDK-produced alias retains the identity type.
const invalid: Promise<number> = reflected.actorId();
void [
  oldRemote,
  dynamicView,
  remoteView,
  dynamicAlias,
  dynamicViewAlias,
  remoteAlias,
  remoteByIdAlias,
  createdAlias,
  reflectedAlias,
  invalid,
];
