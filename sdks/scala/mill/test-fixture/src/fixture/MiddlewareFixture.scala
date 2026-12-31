package fixture

import golem.runtime.annotations.{functionDefinition, functionMiddleware, toolDefinition, toolMiddleware, universalFunctionMiddleware}
import golem.schema._
import golem.tool.{
  ToolInvokeError,
  ToolMiddlewareResult,
  UniversalToolMiddleware,
  UniversalToolMiddlewareInvocation,
  UniversalToolUnderlying
}

import scala.concurrent.Future
import scala.util._

@functionDefinition(name = "presented", version = "1.0.0")
trait Presented {
  def call(value: String): String
  def inspect(value: Try[String]): Try[String]
}

@toolDefinition(name = "backend", version = "1.0.0")
trait Backend {
  def execute(value: String): String
}

@functionMiddleware(name = "transparent")
final class Transparent extends PresentedMiddleware {
  def call(
    underlying: PresentedUnderlying,
    value: String
  ): Future[Either[ToolInvokeError[Nothing], String]] =
    underlying.call(value).toMiddlewareResult

  def inspect(
    underlying: PresentedUnderlying,
    value: Try[String]
  ): Future[Either[ToolInvokeError[Nothing], Try[String]]] =
    underlying.inspect(value).toMiddlewareResult
}

@toolMiddleware(name = "adapter")
final class Adapter extends PresentedMiddleware.Adapter[BackendUnderlying] {
  def call(
    underlying: BackendUnderlying,
    value: String
  ): Future[Either[ToolInvokeError[Nothing], String]] =
    underlying.execute(value).toMiddlewareResult

  def inspect(
    underlying: BackendUnderlying,
    value: Try[String]
  ): Future[Either[ToolInvokeError[Nothing], Try[String]]] =
    Future.successful(Right(value))
}

@universalFunctionMiddleware(name = "universal")
final class Universal extends UniversalToolMiddleware {
  def invoke(
    invocation: UniversalToolMiddlewareInvocation,
    underlying: UniversalToolUnderlying
  ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolMiddlewareResult]] =
    underlying.invoke(invocation.commandPath, invocation.input, invocation.stdin)
}
