import { Effect } from "effect"
import type * as Core from "golem:core/types@2.0.0"
import type * as Host from "golem:agent/host@2.0.0"
import { withSignal } from "wasm-rquickjs:import-abort"
import { makeInvocation } from "../rpc.js"
import { restoreEncodedCapabilities } from "../schema-model/wit.js"
import { discardRejectedPayload, discardSchemaValueTree } from "./discardRejectedPayload.js"

/** Keep encoded capabilities local until the actual host import consumes them. */
export const withUnsentToolInput = <A, E, R, E2, R2>(
  encode: Effect.Effect<Core.SchemaValueTree, E, R>,
  use: (value: Core.SchemaValueTree, transfer: () => void) => Effect.Effect<A, E2, R2>,
) =>
  Effect.uninterruptibleMask((restore) =>
    Effect.flatMap(restore(encode), (value) => {
      let transferred = false
      return restore(
        Effect.suspend(() =>
          use(value, () => {
            transferred = true
          }),
        ),
      ).pipe(
        Effect.ensuring(
          Effect.promise(async () => {
            if (transferred) return
            restoreEncodedCapabilities({
              ...value,
              valueNodes: value.valueNodes.filter((node) => node.tag !== "stream-value"),
            })
            await discardSchemaValueTree(value)
          }),
        ),
      )
    }),
  )

export const toolInvocation = <A, E, E2, R>(
  acquire: Effect.Effect<Host.Invocation, E>,
  decode: (
    output: Core.Result<Core.TypedSchemaValue | undefined, Core.ToolRpcError>,
  ) => Effect.Effect<A, E2, R>,
) =>
  Effect.acquireRelease(acquire, (raw) =>
    Effect.sync(() => (raw as { [Symbol.dispose]?: () => void })[Symbol.dispose]?.()),
  ).pipe(
    Effect.flatMap((raw) =>
      makeInvocation(
        {
          id: raw.id(),
          status: () => raw.status(),
          await: (signal) => withSignal(signal, () => raw.await_()),
          cancel: () => raw.cancel(),
          drop: () => {},
        },
        (output) =>
          output.tag === "tool"
            ? discardRejectedPayload(
                output.val.tag === "ok"
                  ? output.val.val
                  : output.val.val.tag === "remote-tool-error" &&
                      output.val.val.val.tag === "custom-error"
                    ? output.val.val.val.val.payload
                    : undefined,
                Effect.suspend(() => decode(output.val)),
              )
            : Effect.fail({
                _tag: "RpcCallError" as const,
                cause: { tag: "protocol-error" as const, val: "expected a tool invocation output" },
              }),
      ),
    ),
  )
