import {
  ToolResultDecoder as HostToolResultDecoder,
  type Invocation as HostInvocation,
} from "golem:agent/host@2.0.0"
import type * as Core from "golem:core/types@2.0.0"
import { withSignal } from "wasm-rquickjs:import-abort"

/**
 * The result that a client expects of one tool command. All handles of the command share it, so
 * its schema crosses the component boundary once, when a handle first awaits a result.
 */
export class ToolResultDecoder {
  #host?: { readonly decoder: HostToolResultDecoder; readonly graph: Core.SchemaGraph | undefined }

  /** `expected` returns the declared result, or `undefined` for a command that declares none. */
  constructor(private readonly expected: () => Core.SchemaGraph | undefined) {}

  /**
   * Awaits the invocation. The host refuses a result of another declared type, so the value gets
   * the expected schema back.
   */
  async await(
    raw: HostInvocation,
    signal: AbortSignal,
  ): Promise<Core.TypedSchemaValue | undefined> {
    if (!this.#host) {
      const graph = this.expected()
      this.#host = { decoder: new HostToolResultDecoder(graph), graph }
    }
    const { decoder, graph } = this.#host
    const value = await withSignal(signal, () => raw.awaitTool(decoder))
    if (value === undefined) return undefined
    if (!graph) throw new Error("A command without a declared result returned a value")
    return { graph, value }
  }
}
