import { Effect } from "effect"
import { AgentIdentity, Bridge, DynamicClient, Reflection } from "@golemcloud/effect-golem"

declare const identity: AgentIdentity.Identity
declare const reflected: Reflection.ReflectedPhantomClient
const oldReflected: Reflection.ReflectedPhantomClient = {
  agentId: identity,
  client: reflected.client,
  phantomId: reflected.phantomId,
}
declare const method: DynamicClient.DynamicAgentClient["method"]
const oldDynamic: DynamicClient.DynamicAgentClient = { agentId: "id", method }
declare const remoteMembers: Omit<Bridge.RemoteAgentHandle, "agentId" | "actorId">
const oldRemote: Bridge.RemoteAgentHandle = { agentId: "id", ...remoteMembers }
// @ts-expect-error Caller-created records need not contain SDK aliases.
const reflectedView: Reflection.ReflectedPhantomClientView = oldReflected
// @ts-expect-error Caller-created records need not contain SDK aliases.
const dynamicView: DynamicClient.DynamicAgentClientView = oldDynamic
// @ts-expect-error Caller-created records need not contain SDK aliases.
const remoteView: Bridge.RemoteAgentHandleView = oldRemote

declare const factory: Reflection.DurableClientFactory
const check = Effect.gen(function* () {
  const dynamic = yield* identity.dynamicClient()
  const bound = yield* DynamicClient.bind(identity)
  const remote = yield* Bridge.resolveRemoteAgent(
    "Views",
    { tag: "record", fields: [] },
    undefined,
    [],
    "durable",
  )
  const phantom = yield* factory.newPhantom({})
  const valuePhantom = yield* factory.newPhantomValue(identity.constructorValue)
  const ids: string[] = [dynamic.actorId, bound.actorId, remote.actorId]
  const identities: AgentIdentity.Identity[] = [phantom.actorId, valuePhantom.actorId]
  // @ts-expect-error The SDK-produced alias retains the identity type.
  const invalid: number = phantom.actorId
  void [ids, identities, invalid]
})
void [reflectedView, dynamicView, remoteView, check]
