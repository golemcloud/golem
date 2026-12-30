import type { AgentId } from "../AgentId.js"
import type { Uuid } from "../Ids.js"
import type { InvocationId } from "../InvocationId.js"

const prototype = Object.freeze(
  Object.create(Object.prototype, {
    toString: {
      value(this: InvocationId): string {
        return `${this.toolName === undefined ? this.agentId : `tool:${encodeURIComponent(this.toolName)}`}.${this.uuid}`
      },
    },
  }),
)

/** Build an immutable invocation ID whose `toString` returns `<agent-id>.<uuid>`. */
export const makeInvocationId = (
  owner: AgentId | { readonly tool: string },
  uuid: Uuid,
): InvocationId =>
  Object.freeze(
    Object.assign(
      Object.create(prototype) as object,
      typeof owner === "string" ? { agentId: owner, uuid } : { toolName: owner.tool, uuid },
    ),
  )
