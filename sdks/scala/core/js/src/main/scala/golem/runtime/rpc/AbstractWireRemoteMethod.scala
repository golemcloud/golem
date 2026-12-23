package golem.runtime.rpc

import golem.{CancellationSignal, Datetime}
import golem.runtime.WireClientMethod
import scala.concurrent.Future

abstract class AbstractWireRemoteMethod[Trait, In, Out] protected (
  resolved: AgentClientRuntime.WireResolvedAgent[Trait],
  methodName: String
) {
  protected final lazy val method: WireClientMethod[Trait] { type Input = In; type Output = Out } =
    resolved.methodByName[In, Out](methodName)
  protected final def awaitWith(input: In, signal: CancellationSignal = CancellationSignal.never): Future[Out] =
    resolved.await(method, input, signal)
  protected final def awaitWithMetadata(
    input: In,
    signal: CancellationSignal = CancellationSignal.never
  ): Future[InvocationResult[Out]] =
    resolved.awaitWithMetadata(method, input, signal)
  protected final def triggerWith(input: In): Future[Invocation[Out]]                  = resolved.trigger(method, input)
  protected final def scheduleWith(input: In, when: Datetime): Future[Invocation[Out]] =
    resolved.schedule(method, when, input)
}
