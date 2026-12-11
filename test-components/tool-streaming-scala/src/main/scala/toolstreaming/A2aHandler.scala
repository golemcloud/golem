package toolstreaming

import golem.{BaseAgent, UInt, ULong}
import golem.runtime.annotations.*
import golem.schema.{AgentStream, Multimodal, TaskUpdate}
import zio.blocks.schema.Schema
import zio.blocks.schema.json.Json

import golem.concurrent.Implicits.global

import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.annotation.JSImport

/**
 * The declared errors of the A2A handler. `rejected` is the case that
 * completes an A2A task as rejected.
 */
enum ScalaHandlerError derives Schema {
  @unwrappedPayload case rejected(value: String)
  @unwrappedPayload case unavailable(value: String)
}

@agentDefinition(
  a2a = A2a(
    handler = "onMessage",
    accepts = Array("text/plain"),
    produces = Array("text/plain", "application/json"),
    skills = Array(A2aSkill(id = "echo", name = "Echo", tags = Array("test"), examples = Array("hello")))
  )
)
trait ScalaA2aHandler extends BaseAgent {
  class Id(val name: String)

  /**
   * Echoes the message with a count of the messages handled so far. A message
   * whose first part is the text `reject` is rejected.
   */
  def onMessage(message: Multimodal): Either[ScalaHandlerError, Multimodal]

  /** Streams `count` progress updates and then the last part of artifact `result`. */
  def updates(count: UInt, delayMs: ULong): AgentStream[TaskUpdate]

  def handled(): UInt
}

@agentImplementation()
final class ScalaA2aHandlerImpl(name: String) extends ScalaA2aHandler {
  private var handledCount = 0

  override def onMessage(message: Multimodal): Either[ScalaHandlerError, Multimodal] =
    message.parts.headOption match {
      case Some(Multimodal.TextPart("reject", _)) => Left(ScalaHandlerError.rejected("rejected by the handler"))
      case _                                      =>
        handledCount += 1
        val count = Multimodal.data(Json.Object("handled" -> Json.Number(handledCount)))
        Right(Multimodal(message.parts :+ count))
    }

  override def updates(count: UInt, delayMs: ULong): AgentStream[TaskUpdate] = {
    var next = 0L
    AgentStream.fromPull { () =>
      val index = next
      next += 1
      if (index < count.value) {
        val delay =
          if (delayMs.value == 0) Future.unit
          else Clock.waitFor(js.BigInt((delayMs.value * 1000000).toString)).toFuture
        delay.map(_ => Some(TaskUpdate.progress(Multimodal.text(s"step-$index"))))
      } else if (index == count.value) {
        val parts = List(Multimodal.text("done"), Multimodal.binary(Array[Byte](1, 2, 3), "image/png"))
        Future.successful(Some(TaskUpdate.artifact("result", parts, append = true, last = true)))
      } else Future.successful(None)
    }
  }

  override def handled(): UInt = UInt(handledCount.toLong)
}

@js.native
@JSImport("wasi:clocks/monotonic-clock@0.3.0", JSImport.Namespace)
private object Clock extends js.Object {
  def waitFor(duration: js.BigInt): js.Promise[Unit] = js.native
}
