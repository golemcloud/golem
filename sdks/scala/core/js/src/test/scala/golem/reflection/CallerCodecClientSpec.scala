/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.reflection

import golem.host.SchemaWireInterop
import golem.host.js.JsUuid
import golem.runtime.{InputRecordCodec, OutputCodec}
import golem.schema.{AgentStream, IntoSchema}
import golem.schema.wire.SchemaWire
import zio._
import zio.test._

import scala.concurrent.{ExecutionContext, Future}
import scala.scalajs.js

object CallerCodecClientSpec extends ZIOSpecDefault {
  private implicit val streamContext: ExecutionContext = scala.scalajs.concurrent.JSExecutionContext.Implicits.queue

  private val target = AgentClientDefinition.full("Target", InputRecordCodec.unit)

  override def spec = suite("CallerCodecClientSpec")(
    test("an awaited result that the output codec refuses closes its stream once") {
      ZIO
        .foreach(
          List(
            target.method("text", InputRecordCodec.unit, OutputCodec.single[String]),
            target.method("unit", InputRecordCodec.unit, OutputCodec.unit[Unit])
          )
        ) { method =>
          val global   = js.Dynamic.global.globalThis
          val previous = global.selectDynamic("__golemScalaTestHost")
          val closed   = scala.concurrent.Promise[Unit]()
          var closes   = 0
          val stream   = AgentStream.fromPull[String](
            () => Future.successful(None),
            () => { closes += 1; closed.trySuccess(()); Future.successful(()) }
          )
          val agentId = golem.host.js.JsAgentId.fromAgentId(golem.AgentId(new java.util.UUID(0L, 1L)))
          (for {
            payload <- ZIO.fromFuture(_ =>
                         SchemaWireInterop.typedToJsAsync(
                           SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(stream))
                         )
                       )
            _ = global.updateDynamic("__golemScalaTestHost")(
                  js.Dynamic.literal(
                    "wasmRpcInvokeAndAwait" -> js.Any.fromFunction3((_: js.Any, _: js.Any, _: js.Any) =>
                      js.Dynamic.literal(
                        "metadata" -> js.Dynamic.literal(
                          "agentId"      -> agentId,
                          "invocationId" -> js.Dynamic.literal(
                            "owner" -> js.Dynamic.literal("tag" -> "agent", "val" -> agentId),
                            "id"    -> JsUuid.fromUuid(new java.util.UUID(0L, 2L))
                          )
                        ),
                        "result" -> payload.value
                      )
                    )
                  )
                )
            client <- ZIO.fromFuture(_ => target.client.upsert(()))
            result <- ZIO.fromFuture(_ => client.toOption.get.method(method).invoke(()))
            _      <- ZIO.fromFuture(_ => closed.future).timeoutFail(new Exception("the stream was not closed"))(5.seconds)
          } yield assertTrue(result.left.exists(_.isInstanceOf[GolemReflectError.SchemaDecode]), closes == 1))
            .ensuring(ZIO.succeed(global.updateDynamic("__golemScalaTestHost")(previous)))
        }
        .map(_.reduce(_ && _))
    } @@ TestAspect.withLiveClock
  )
}
