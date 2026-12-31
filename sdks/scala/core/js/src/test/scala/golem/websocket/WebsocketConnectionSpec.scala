/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 */
package golem.websocket

import scala.scalajs.js
import scala.scalajs.js.JSConverters._
import scala.concurrent.Promise
import zio.ZIO
import zio.test._

object WebsocketConnectionSpec extends ZIOSpecDefault {
  private final class Recorded {
    var connects: Vector[(String, js.Any, js.Any)] = Vector.empty
  }

  private def install(connection: js.Object): Recorded = {
    val recorded = new Recorded
    js.Dynamic.global.globalThis.updateDynamic("__golemScalaTestHost")(
      js.Dynamic.literal(websocketConnect =
        (
          (url: String, headers: js.Any, policy: js.Any) => {
            recorded.connects :+= ((url, headers, policy))
            js.Promise.resolve[js.Any](connection)
          }
        ): js.Function3[String, js.Any, js.Any, js.Promise[js.Any]]
      )
    )
    recorded
  }

  private def throwing(error: js.Any): js.Function0[js.Any] = () => throw js.JavaScriptException(error)

  override def spec = suite("WebsocketConnectionSpec")(
    test("connect without a policy sends none, so the host default applies; a policy is sent as given") {
      val recorded = install(js.Dynamic.literal())
      ZIO.fromFuture { implicit ec =>
        for {
          _ <- WebsocketConnection.connect("wss://peer")
          _ <- WebsocketConnection.connect(
                 "wss://peer",
                 Seq("authorization" -> "token"),
                 Some(ReconstructionPolicy.ReconnectAutomatically)
               )
          _ <- WebsocketConnection.connect(
                 "wss://peer",
                 reconstructionPolicy = Some(ReconstructionPolicy.ReportConnectionLoss)
               )
        } yield ()
      }.map { _ =>
        val (absent, automatic, report) = (recorded.connects(0), recorded.connects(1), recorded.connects(2))
        assertTrue(
          recorded.connects.size == 3,
          js.isUndefined(absent._2),
          js.isUndefined(absent._3),
          js.JSON.stringify(automatic._2) == """[["authorization","token"]]""",
          automatic._3.asInstanceOf[String] == "reconnect-automatically",
          report._3.asInstanceOf[String] == "report-connection-loss"
        )
      }
    },
    test("session-lost is its own typed error on every operation, apart from ordinary failures") {
      val loss = js.Dynamic.literal(tag = "session-lost")
      install(
        js.Dynamic.literal(
          send = throwing(loss),
          close = throwing(js.Dynamic.newInstance(js.Dynamic.global.Error)("host", js.Dynamic.literal(cause = loss))),
          receive = (() => js.Promise.reject(loss)): js.Function0[js.Any],
          receiveWithTimeout = ((_: js.Any) => js.Promise.reject(loss)): js.Function1[js.Any, js.Any]
        )
      )
      ZIO.fromFuture { implicit ec =>
        for {
          connected <- WebsocketConnection.connect("wss://peer")
          connection = connected.toOption.get
          sent      <- connection.send(WebsocketMessage.Text("hello"))
          closed    <- connection.close()
          received  <- connection.receive()
          timed     <- connection.receiveWithTimeout(5)
        } yield (sent, closed, received, timed)
      }.map { case (sent, closed, received, timed) =>
        assertTrue(
          sent == Left(WebsocketError.SessionLost),
          closed == Left(WebsocketError.SessionLost),
          received == Left(WebsocketError.SessionLost),
          timed == Left(WebsocketError.SessionLost)
        )
      }
    },
    test("connection and close failures keep their own cases") {
      install(js.Dynamic.literal())
      js.Dynamic.global.globalThis.__golemScalaTestHost.updateDynamic("websocketConnect")(
        throwing(js.Dynamic.literal(tag = "connection-failure", `val` = "refused"))
      )
      val refused = WebsocketConnection.connect("wss://peer")
      install(
        js.Dynamic.literal(
          receive = (
            () =>
              js.Promise.reject(
                js.Dynamic.literal(tag = "closed", `val` = js.Dynamic.literal(code = 1001, reason = "bye"))
              )
          ): js.Function0[js.Any]
        )
      )
      ZIO.fromFuture { implicit ec =>
        for {
          rejected   <- refused
          connection <- WebsocketConnection.connect("wss://peer")
          closed     <- connection.toOption.get.receive()
        } yield (rejected, closed)
      }.map { case (rejected, closed) =>
        assertTrue(
          rejected == Left(WebsocketError.ConnectionFailure("refused")),
          closed == Left(WebsocketError.Closed(Some(CloseInfo(1001, "bye"))))
        )
      }
    },
    test("send and close wait for their independent host results") {
      import golem.concurrent.Implicits.global

      val send  = Promise[js.Any]()
      val close = Promise[js.Any]()
      install(
        js.Dynamic.literal(
          send = ((_: js.Any) => send.future.toJSPromise): js.Function1[js.Any, js.Promise[js.Any]],
          close = (() => close.future.toJSPromise): js.Function0[js.Promise[js.Any]]
        )
      )
      ZIO.fromFuture { implicit ec =>
        WebsocketConnection.connect("wss://peer").flatMap { connected =>
          val connection = connected.toOption.get
          val sent       = connection.send(WebsocketMessage.Text("held"))
          val closed     = connection.close()
          Predef.assert(sent.value.isEmpty && closed.value.isEmpty)
          send.success(())
          sent.flatMap { result =>
            Predef.assert(result == Right(()))
            Predef.assert(closed.value.isEmpty)
            close.failure(js.JavaScriptException(js.Dynamic.literal(tag = "session-lost")))
            closed
          }
        }
      }.map(result => assertTrue(result == Left(WebsocketError.SessionLost)))
    },
    test("messages round-trip text and binary frames") {
      var sent = Vector.empty[js.Dynamic]
      install(
        js.Dynamic.literal(
          send = ((message: js.Dynamic) => { sent :+= message; js.Promise.resolve[js.Any](()) }): js.Function1[
            js.Dynamic,
            js.Promise[js.Any]
          ],
          receiveWithTimeout = (
            (_: js.Any) =>
              js.Promise.resolve[js.Any](
                js.Dynamic.literal(tag = "binary", `val` = new js.typedarray.Uint8Array(js.Array[Short](1, 255)))
              )
          ): js.Function1[js.Any, js.Any]
        )
      )
      ZIO.fromFuture { implicit ec =>
        for {
          connected <- WebsocketConnection.connect("wss://peer")
          connection = connected.toOption.get
          _         <- connection.send(WebsocketMessage.Text("hi"))
          _         <- connection.send(WebsocketMessage.Binary(Vector(1.toByte, -1.toByte)))
          received  <- connection.receiveWithTimeout(5)
        } yield received
      }.map { received =>
        assertTrue(
          sent(0).tag.asInstanceOf[String] == "text",
          sent(0).selectDynamic("val").asInstanceOf[String] == "hi",
          sent(1).selectDynamic("val").asInstanceOf[js.typedarray.Uint8Array](1) == 255,
          received == Right(Some(WebsocketMessage.Binary(Vector(1.toByte, -1.toByte))))
        )
      }
    }
  ) @@ TestAspect.sequential
}
