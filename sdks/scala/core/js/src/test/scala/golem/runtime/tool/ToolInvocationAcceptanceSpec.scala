/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 */

package golem.runtime.tool

import golem.{AgentId, Datetime, InvocationId}
import golem.host.{SchemaWireInterop, ToolWireInterop}
import golem.host.js.{JsAgentId, JsUuid}
import golem.runtime.rpc.{AgentRpcError, AgentRpcException, InvocationStatus}
import golem.runtime.rpc.host.WasmRpcApi
import golem.host.js.schema.JsSchemaGraph
import golem.runtime.tool.client.{ToolResultDecoder, ToolRpcClient}
import golem.schema.{AgentStream, IntoSchema, SchemaValue}
import golem.schema.wire.SchemaWire
import golem.tool._
import golem.concurrent.Implicits.global
import golem.tool.wire.{WitCustomToolError, WitToolError}
import zio.ZIO
import zio.test._

import scala.scalajs.js
import scala.concurrent.{Future, Promise}
import zio.blocks.async.*
import zio.blocks.streams.{JvmType, Stream}

object ToolInvocationAcceptanceSpec extends ZIOSpecDefault {
  private val uuid                                                  = java.util.UUID.fromString("3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
  private val input                                                 = IntoSchema[String].toTyped("nested-input")
  private val wireInput                                             = SchemaWire.typedSchemaValueToWit(input)
  private val encoded                                               = SchemaWireInterop.typedToJs(wireInput)
  private val decodeError: NamedToolError => Either[String, String] = error =>
    if (error.name == "rejected") Right(error.payload.value.asInstanceOf[SchemaValue.StringValue].value)
    else Left("undeclared")

  private def variant(tag: String, value: js.Any): js.Dynamic = js.Dynamic.literal(tag = tag, `val` = value)

  private final class Host(owner: InvocationId.Owner) {
    val id                             = InvocationId(owner, uuid)
    var calls                          = List.empty[(String, List[String])]
    var lookedUp: Option[InvocationId] = None
    var toolOutcome: js.Any            = encoded
    var decoders                       = List.empty[js.Dynamic]
    var outerFailure: Option[js.Any]   = None
    private val rawId                  = js.Dynamic.literal(
      owner = owner match {
        case InvocationId.Owner.Agent(agent) => variant("agent", JsAgentId.fromAgentId(agent))
        case InvocationId.Owner.Tool(name)   => variant("tool", name)
      },
      id = JsUuid.fromUuid(uuid)
    )
    val raw = js.Dynamic.literal(
      "id"     -> js.Any.fromFunction0(() => rawId),
      "status" -> js.Any.fromFunction0(() => js.Promise.resolve("completed")),
      "cancel" -> js.Any.fromFunction0(() => js.Promise.resolve(false)),
      "await_" -> js.Any.fromFunction0(() =>
        outerFailure.fold(js.Promise.resolve[js.Any](variant("tool", toolOutcome)))(js.Promise.reject)
      ),
      "awaitTool" -> js.Any.fromFunction1 { (decoder: js.Dynamic) =>
        decoders = decoders :+ decoder
        outerFailure.fold(js.Promise.resolve[js.Any](toolOutcome.asInstanceOf[js.Dynamic].value))(js.Promise.reject)
      }
    )
    private val rpc = js.Dynamic.literal(
      "trigger" -> js.Any.fromFunction3 { (path: js.Array[String], _: js.Any, stdin: js.Any) =>
        scala.Predef.assert(js.isUndefined(stdin))
        calls = calls :+ ("trigger" -> path.toList)
        js.Promise.resolve(raw)
      },
      "schedule" -> js.Any.fromFunction3 { (_: js.Any, path: js.Array[String], _: js.Any) =>
        calls = calls :+ ("schedule" -> path.toList)
        js.Promise.resolve(raw)
      }
    )
    def install(): Unit =
      js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
        js.Dynamic.literal(
          "createToolRpc" -> js.Any.fromFunction1 { (name: String) =>
            scala.Predef.assert(name == "lookup-alias"); rpc
          },
          "invocationGet" -> js.Any.fromFunction1 { (value: js.Any) =>
            lookedUp = Some(WasmRpcApi.invocationIdFromJs(value.asInstanceOf[WasmRpcApi.RawInvocationIdRecord]))
            raw
          }
        )
      )
    def declared(name: String): Unit = {
      val custom = ToolWireInterop.toolErrorToJs(WitToolError.CustomError(WitCustomToolError(name, wireInput)))
      outerFailure = Some(variant("remote-tool-error", custom))
    }
  }

  def spec = suite("tool invocation acceptance")(
    test("model and wire acceptance round-trip agent, tool and UUID-shaped tool owners through text and host records") {
      val owners =
        List(
          InvocationId.Owner.Tool("standalone-tool"),
          InvocationId.Owner.Tool("aa1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"),
          InvocationId.Owner.Agent(AgentId(new java.util.UUID(0L, 1L)))
        )
      ZIO
        .foreach(owners) { owner =>
          val host   = new Host(owner)
          val result = ToolResultDecoder.wire(Some(wireInput.graph))
          host.install()
          for {
            triggered <-
              ZIO.fromFuture(_ =>
                ToolRpcClient.trigger("lookup-alias", List("nested", "run"), input, None, Some(result), decodeError)
              )
            scheduled <- ZIO.fromFuture(_ =>
                           ToolRpcClient.scheduleWire[Nothing, String](
                             "lookup-alias",
                             Datetime.fromEpochMillis(1000),
                             List("nested", "run"),
                             Right(wireInput),
                             result,
                             _ => Left("undeclared")
                           )(_ => Right("decoded"))
                         )
            handle     = triggered.toOption.get
            typed      = scheduled.toOption.get
            value     <- ZIO.fromFuture(_ => handle.awaitResult())
            wireValue <- ZIO.fromFuture(_ => typed.awaitResult())
            rebuilt    = ToolRpcClient.get(InvocationId.parse(handle.id.toString).toOption.get, Some(result), decodeError)
            again     <- ZIO.fromFuture(_ => rebuilt.awaitResult())
            dynamic    = ToolRpcClient.get(host.id, None, decodeError)
            untyped   <- ZIO.fromFuture(_ => dynamic.awaitResult())
            status    <- ZIO.fromFuture(_ => rebuilt.status())
            cancelled <- ZIO.fromFuture(_ => rebuilt.cancel())
          } yield assertTrue(
            handle.id == host.id,
            typed.id == host.id,
            rebuilt.id == host.id,
            host.lookedUp.contains(host.id),
            value == again,
            value == untyped,
            host.decoders.size == 3,
            host.decoders.forall(js.special.strictEquals(_, host.decoders.head)),
            SchemaWireInterop.graphFromJs(host.decoders.head.schema.asInstanceOf[JsSchemaGraph]) == wireInput.graph,
            value.toOption.get.result.contains(input),
            wireValue == Right("decoded"),
            status == InvocationStatus.Completed,
            !cancelled,
            host.calls == List("trigger" -> List("nested", "run"), "schedule" -> List("nested", "run"))
          )
        }
        .map(_.reduce(_ && _))
    },
    test("rejected accepted payloads and decoder exceptions release terminal streams exactly once") {
      ZIO
        .foreach(List("wire-unknown", "wire-wrong", "wire-throw", "model-wrong", "model-throw", "model-error-throw")) {
          mode =>
            val host = new Host(InvocationId.Owner.Tool("standalone-tool"))
            host.install()
            var releases = 0
            val released = Promise[Unit]()
            val stream   = AgentStream.fromPull[String](
              () => Future.successful(None),
              () => {
                releases += 1; released.trySuccess(()); Future.successful(())
              }
            )
            val payload = SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(stream))
            for {
              encoded <- ZIO.fromFuture(_ => SchemaWireInterop.typedToJsAsync(payload))
              _        = host.toolOutcome = encoded
              _        = host.outerFailure =
                    if (mode.endsWith("unknown") || mode == "model-error-throw")
                      Some(
                        variant(
                          "remote-tool-error",
                          variant("custom-error", js.Dynamic.literal(name = "unknown", payload = encoded))
                        )
                      )
                    else None
              result <- ZIO.fromFuture { _ =>
                          if (mode.startsWith("wire"))
                            ToolRpcClient
                              .triggerWire[Nothing, String](
                                "lookup-alias",
                                Nil,
                                Right(wireInput),
                                None,
                                ToolResultDecoder.wire(Some(payload.graph)),
                                _ => Left("undeclared")
                              ) { _ =>
                                if (mode.endsWith("throw")) throw new IllegalArgumentException("decode failed")
                                else Left(ToolError.MalformedRemoteOutput("wrong result"))
                              }
                              .flatMap(_.toOption.get.awaitResult())
                              .map(_.isLeft)
                              .recover { case _: IllegalArgumentException => mode.endsWith("throw") }
                          else {
                            ToolRpcClient
                              .trigger[String](
                                "lookup-alias",
                                Nil,
                                input,
                                None,
                                None,
                                _ => throw new IllegalArgumentException("error decode failed")
                              )
                              .flatMap { accepted =>
                                ToolRpcClient
                                  .decodeInvocation(accepted.toOption.get) { _ =>
                                    if (mode.endsWith("throw")) throw new IllegalArgumentException("decode failed")
                                    else Left(ToolError.MalformedRemoteOutput("wrong result"))
                                  }
                                  .awaitResult()
                              }
                              .map(_.isLeft)
                              .recover { case _: IllegalArgumentException => mode.endsWith("throw") }
                          }
                        }
              _ <- ZIO.fromFuture(_ => released.future)
            } yield assertTrue(result, releases == 1)
        }
        .map(_.reduce(_ && _))
    },
    test("accepted success and declared or unknown error payloads retain caller-owned streams") {
      ZIO
        .foreach(List("wire-success", "wire-error", "model-success", "model-error", "model-unknown")) { mode =>
          val host = new Host(InvocationId.Owner.Tool("standalone-tool"))
          host.install()
          var releases = 0
          val released = Promise[Unit]()
          val stream   = AgentStream.fromPull[String](
            () => Future.successful(None),
            () => {
              releases += 1; released.trySuccess(()); Future.successful(())
            }
          )
          val payload = SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(stream))
          for {
            encoded <- ZIO.fromFuture(_ => SchemaWireInterop.typedToJsAsync(payload))
            _        = host.toolOutcome = encoded
            _        = host.outerFailure =
                  if (mode.endsWith("success")) None
                  else
                    Some(
                      variant(
                        "remote-tool-error",
                        variant("custom-error", js.Dynamic.literal(name = "retained", payload = encoded))
                      )
                    )
            terminal <- ZIO.fromFuture { _ =>
                          if (mode.startsWith("wire"))
                            ToolRpcClient
                              .getWire[golem.schema.TypedSchemaValue, golem.schema.TypedSchemaValue](
                                host.id,
                                ToolResultDecoder.wire(Some(payload.graph)),
                                error => Right(SchemaWire.typedSchemaValueFromWit(error.payload))
                              ) { result =>
                                Right(SchemaWire.typedSchemaValueFromWit(result.result.get))
                              }
                              .awaitResult()
                          else
                            ToolRpcClient
                              .decodeInvocation(
                                ToolRpcClient.get[golem.schema.TypedSchemaValue](
                                  host.id,
                                  None,
                                  error => if (mode.endsWith("unknown")) Left("undeclared") else Right(error.payload)
                                )
                              )(result => Right(result.result.get))
                              .awaitResult()
                        }
            retained = releases == 0
            _        = terminal match {
                  case Right(value)                               => SchemaWire.releaseOwned(value.value)
                  case Left(ToolError.Tool(value))                => SchemaWire.releaseOwned(value.value)
                  case Left(ToolError.UnknownToolError(_, value)) => SchemaWire.releaseOwned(value.value)
                  case other                                      => throw new IllegalStateException(s"unexpected terminal $other")
                }
            _ <- ZIO.fromFuture(_ => released.future)
          } yield assertTrue(retained, releases == 1)
        }
        .map(_.reduce(_ && _))
    },
    test("acceptance rolls back only untransferred lowered inputs, stdin endpoints and producers") {
      ZIO
        .foreach(List("construct", "stdin", "pump", "closed", "trigger", "schedule")) { mode =>
          var releases      = 0
          var drops         = 0
          var cancellations = 0
          var imports       = 0
          val released      = Promise[Unit]()
          val closed        = Promise[Unit]()
          val blocked       = Promise[Unit]()
          val cancelled     = Promise[Unit]()
          val source        = AgentStream.fromPull[String](
            () => Future.successful(None),
            () => {
              releases += 1; released.trySuccess(()); Future.successful(())
            }
          )
          val value = IntoSchema[AgentStream[String]].toTyped(source)
          val stdin = new ToolInputStream {
            def stream: Stream[ByteStreamFailure, Byte] =
              if (mode == "pump") throw new IllegalArgumentException("pump setup failed")
              else
                Stream.unfoldAsync(())(_ => Async.fromFuture(blocked.future).map(_ => Option.empty[(Byte, Unit)]))(using
                  JvmType.Infer.byte
                )
            def cancel(): Future[Unit] = {
              cancellations += 1; cancelled.trySuccess(()); blocked.trySuccess(()); Future.successful(())
            }
          }
          val target = js.Dynamic.literal()
          js.Dynamic.global.Reflect.set(
            target,
            js.Dynamic.global.Symbol.selectDynamic("dispose"),
            js.Any.fromFunction0 { () =>
              drops += 1; closed.trySuccess(()); ()
            }
          )
          val rpc = js.Dynamic.literal(
            "trigger" -> js.Any.fromFunction3 { (_: js.Any, _: js.Any, _: js.Any) =>
              imports += 1; throw new IllegalArgumentException("trigger failed")
            },
            "schedule" -> js.Any.fromFunction3 { (_: js.Any, _: js.Any, _: js.Any) =>
              imports += 1; throw new IllegalArgumentException("schedule failed")
            }
          )
          js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
            js.Dynamic.literal(
              "createToolRpc" -> js.Any.fromFunction1 { (_: String) =>
                if (mode == "construct") throw new IllegalArgumentException("construction failed") else rpc
              },
              "createStdin" -> js.Any.fromFunction0 { () =>
                if (mode == "stdin") js.Promise.reject(new IllegalArgumentException("stdin setup failed"))
                else
                  js.Promise.resolve[js.Array[js.Any]](
                    js.Array[js.Any](
                      js.Dynamic.literal(),
                      target,
                      js.Dynamic.literal("wait" -> js.Any.fromFunction0 { () =>
                        if (mode == "closed") throw new IllegalArgumentException("closed setup failed")
                        golem.FutureInterop.toPromise(closed.future)
                      })
                    )
                  )
              }
            )
          )
          for {
            result <-
              ZIO.fromFuture { _ =>
                if (mode == "schedule")
                  ToolRpcClient
                    .schedule[Nothing](
                      "lookup-alias",
                      Datetime.fromEpochMillis(0),
                      Nil,
                      value,
                      None,
                      _ => Left("undeclared")
                    )
                else
                  ToolRpcClient.trigger[Nothing]("lookup-alias", Nil, value, Some(stdin), None, _ => Left("undeclared"))
              }
            untouched = releases == 0
            _         = if (mode == "construct") SchemaWire.releaseOwned(value.value)
            _        <- ZIO.fromFuture(_ => released.future)
            _        <- if (Set("trigger", "pump", "closed")(mode)) ZIO.fromFuture(_ => cancelled.future) else ZIO.unit
          } yield assertTrue(
            result.isLeft,
            releases == 1,
            if (mode == "construct") untouched else true,
            drops == (if (Set("trigger", "pump", "closed")(mode)) 1 else 0),
            cancellations == (if (Set("trigger", "pump", "closed")(mode)) 1 else 0),
            imports == (if (mode == "trigger" || mode == "schedule") 1 else 0)
          )
        }
        .map(_.reduce(_ && _))
    },
    test("typed and unknown tool errors remain terminal values, outer lifecycle errors fail the Future") {
      val host = new Host(InvocationId.Owner.Tool("standalone-tool"))
      host.install()
      host.declared("rejected")
      val model = ToolRpcClient.get(host.id, None, decodeError)
      val wire  = ToolRpcClient.getWire[String, String](
        host.id,
        ToolResultDecoder.wire(None),
        error => if (error.name == "rejected") Right("wire-error") else Left("undeclared")
      )(_ => Right("ok"))
      for {
        declared     <- ZIO.fromFuture(_ => model.awaitResult())
        wireDeclared <- ZIO.fromFuture(_ => wire.awaitResult())
        _             = host.declared("future-error")
        unknown      <- ZIO.fromFuture(_ => model.awaitResult())
        _             = host.outerFailure = Some(variant("cancelled", "withdrawn"))
        failure      <- ZIO.fromFuture(_ => model.awaitResult().failed)
      } yield assertTrue(
        declared == Left(ToolError.Tool("nested-input")),
        wireDeclared == Left(ToolError.Tool("wire-error")),
        unknown == Left(ToolError.UnknownToolError("future-error", input)),
        failure == AgentRpcException(AgentRpcError.Cancelled("withdrawn"))
      )
    }
  ) @@ TestAspect.sequential @@ TestAspect.timeout(zio.Duration.fromSeconds(20)) @@ TestAspect.after(
    ZIO.succeed(js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(js.undefined))
  )
}
