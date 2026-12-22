import { Effect } from "effect"
import { AgentId, Bridge, DynamicClient, Reflection } from "@golemcloud/effect-golem"

declare const id: AgentId.AgentId
declare const method: DynamicClient.DynamicAgentClient["method"]
const oldDynamic: DynamicClient.DynamicAgentClient = { agentId: id, method }
declare const remoteMembers: Omit<Bridge.RemoteAgentHandle, "agentId" | "actorId">
declare const remoteAgentId: Bridge.RemoteAgentHandle["agentId"]
const oldRemote: Bridge.RemoteAgentHandle = { agentId: remoteAgentId, ...remoteMembers }
// @ts-expect-error Caller-created records need not contain SDK aliases.
const dynamicView: DynamicClient.DynamicAgentClientView = oldDynamic
// @ts-expect-error Caller-created records need not contain SDK aliases.
const remoteView: Bridge.RemoteAgentHandleView = oldRemote

const check = Effect.gen(function* () {
  const bound = yield* DynamicClient.bind(id)
  const remote = yield* Bridge.getRemoteAgentById("Views", id)
  const ids: AgentId.AgentId[] = [bound.actorId, yield* remote.actorId]
  const remoteIdEffect: Bridge.RemoteAgentHandle["agentId"] = remote.actorId
  // @ts-expect-error The SDK-produced alias retains the ID type.
  const invalid: number = bound.actorId
  const types: Array<Reflection.ActorType | undefined> = [
    ...(yield* Reflection.getAllActorTypes),
    yield* Reflection.getActorType("Views"),
    yield* Reflection.getActorTypeByActorId(id),
  ]
  void [ids, remoteIdEffect, invalid, types]
})
void [dynamicView, remoteView, check]
