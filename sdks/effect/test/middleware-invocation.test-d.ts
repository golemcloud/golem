import { Effect } from "effect"
import { Middleware as Root } from "@golemcloud/effect-golem"
import * as Middleware from "@golemcloud/effect-golem/middleware"

type Parameters = typeof Middleware.NoParameters.Type
declare const tool: Middleware.MiddlewareInvocation<Parameters>["tool"]
declare const input: Middleware.MiddlewareInvocation<Parameters>["input"]
declare const caller: Middleware.MiddlewareInvocation<Parameters>["caller"]
declare const signal: Middleware.MiddlewareInvocation<Parameters>["signal"]
declare const underlying: Middleware.Underlying

const request = {
  toolName: "example",
  tool,
  commandPath: [],
  input,
  caller,
  signal,
  parameters: {},
}
const rootRequest: Root.MiddlewareInvocation<Parameters> = request
const middlewareRequest: Middleware.MiddlewareInvocation<Parameters> = request
const handler: Middleware.UniversalHandler<Parameters> = () => Effect.succeed({})
const handled = handler(request, underlying)
const options: Middleware.MiddlewareOptions<"example", typeof Middleware.NoParameters> = {
  name: "example",
  parameters: Middleware.NoParameters,
  handler,
}
const optionsHandled = options.handler(request, underlying)
Middleware.universal(options)
Root.universal(options)

Middleware.universal({
  name: "middleware-callback",
  parameters: Middleware.NoParameters,
  handler(invocation) {
    const view: Middleware.MiddlewareInvocationView<Parameters> = invocation
    const name: string = view.functionName
    const metadata: typeof tool = view.function
    void [name, metadata]
    return Effect.succeed({})
  },
})
Root.universal({
  name: "root-callback",
  parameters: Root.NoParameters,
  handler(invocation) {
    const name: string = invocation.functionName
    const metadata: typeof tool = invocation.function
    void [name, metadata]
    return Effect.succeed({})
  },
})

void [rootRequest, middlewareRequest, handled, optionsHandled]
