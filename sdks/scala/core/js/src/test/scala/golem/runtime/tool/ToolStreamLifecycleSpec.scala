/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package golem.runtime.tool

import golem.host.js.tool.{JsByteStreamIterator, JsWasiInputStream, JsWasiOutputStream}
import golem.runtime.tool.client.JsToolRpcTransport
import golem.runtime.tool.host.ToolHostApi
import golem.tool.{ByteStreamFailure, ToolInputStream}
import zio.blocks.async.*
import zio.blocks.streams.{JvmType, Stream}
import zio.blocks.streams.internal.StreamError
import zio.ZIO
import zio.test.*

import scala.concurrent.{Future, Promise}
import scala.scalajs.js

object ToolStreamLifecycleSpec extends ZIOSpecDefault {
  private final case class StreamFixture(stream: js.Object, closeCount: () => Int, iteratorCount: () => Int)

  private def stream(withReturn: Boolean): StreamFixture = {
    var closes    = 0
    var iterators = 0
    val done      = js.Dynamic.literal("done" -> true, "value" -> 0)
    val iterator  = js.Dynamic.literal(
      "next" -> (((() => js.Promise.resolve(done)): js.Function0[js.Promise[js.Dynamic]]))
    )
    if (withReturn)
      iterator.updateDynamic("return")(
        ((() => {
          closes += 1
          js.Promise.resolve(done)
        }): js.Function0[js.Promise[js.Dynamic]])
      )
    val value = js.Dynamic.literal()
    js.Dynamic.global.Reflect.set(
      value,
      js.Symbol.asyncIterator,
      ((() => {
        iterators += 1
        iterator.asInstanceOf[JsByteStreamIterator]
      }): js.Function0[JsByteStreamIterator])
    )
    StreamFixture(value.asInstanceOf[js.Object], () => closes, () => iterators)
  }

  private final class FailingStreamFixture {
    var returns               = 0
    var pulls                 = 0
    private val done          = js.Dynamic.literal("done" -> true, "value" -> 0)
    var released              = false
    private val returned      = Promise[Unit]()
    private val entered       = Promise[Unit]()
    val returnEntered         = entered.future
    def releaseReturn(): Unit = { released = true; returned.success(()) }
    private val iterator      = js.Dynamic.literal(
      "next" -> (((() => {
        pulls += 1
        js.Promise.resolve(
          js.Dynamic.literal(
            "done"  -> false,
            "value" -> js.Dynamic
              .literal("tag" -> "err", "val" -> js.Dynamic.literal("tag" -> "failed", "val" -> "boom"))
          )
        )
      }): js.Function0[js.Promise[js.Dynamic]])),
      "return" -> (((() => {
        returns += 1
        entered.trySuccess(())
        golem.FutureInterop.toPromise(returned.future.map(_ => done)(golem.concurrent.Implicits.global))
      }): js.Function0[js.Promise[js.Dynamic]]))
    )
    val stream: js.Object = {
      val value = js.Dynamic.literal()
      js.Dynamic.global.Reflect.set(
        value,
        js.Symbol.asyncIterator,
        ((() => iterator.asInstanceOf[JsByteStreamIterator]): js.Function0[JsByteStreamIterator])
      )
      value.asInstanceOf[js.Object]
    }
  }

  override def spec: Spec[TestEnvironment, Any] =
    suite("ToolStreamLifecycleSpec")(
      test("input and output wrappers close their JS iterators at most once") {
        val inputFixture  = stream(withReturn = true)
        val outputFixture = stream(withReturn = true)
        val input         = new JsMiddlewareInputStream(inputFixture.stream.asInstanceOf[JsWasiInputStream])
        val output        = new JsMiddlewareOutputStream(outputFixture.stream.asInstanceOf[JsWasiOutputStream])
        for {
          _ <- ZIO.fromFuture(_ => input.close())
          _ <- ZIO.fromFuture(_ => input.close())
          _ <- ZIO.fromFuture(_ => output.close())
          _ <- ZIO.fromFuture(_ => output.close())
        } yield assertTrue(
          inputFixture.closeCount() == 1,
          inputFixture.iteratorCount() == 1,
          outputFixture.closeCount() == 1,
          outputFixture.iteratorCount() == 1
        )
      },
      test("closing a JS stream without iterator return is a successful no-op") {
        val fixture = stream(withReturn = false)
        val input   = new JsMiddlewareInputStream(fixture.stream.asInstanceOf[JsWasiInputStream])
        ZIO.fromFuture(_ => input.close()).map(_ => assertTrue(fixture.closeCount() == 0, fixture.iteratorCount() == 1))
      },
      test("tool input cancellation lazily closes its JS iterator at most once") {
        val fixture = stream(withReturn = true)
        val input   = new JsToolInputStream(fixture.stream.asInstanceOf[ToolHostApi.RawByteStream])
        for {
          _ <- ZIO.succeed(assertTrue(fixture.iteratorCount() == 0))
          _ <- ZIO.fromFuture(_ => input.cancel())
          _ <- ZIO.fromFuture(_ => input.cancel())
          _ <- ZIO.fromFuture(_ => input.close())
        } yield assertTrue(fixture.closeCount() == 1, fixture.iteratorCount() == 1)
      },
      test("reading a failure item closes the tool input's JS iterator before failing") {
        import golem.concurrent.Implicits.global
        val fixture = new FailingStreamFixture
        val input   = new JsToolInputStream(fixture.stream.asInstanceOf[ToolHostApi.RawByteStream])
        val read    = input.stream.startAsync.toFuture.flatMap(_.read[Any](()).toFuture)
        // Whether return() had resolved when the read completed: the failure must wait for it.
        val completedAfterReturn = read.transform(_ => scala.util.Success(fixture.released))
        for {
          _ <-
            ZIO.fromFuture(_ => Future.firstCompletedOf(Seq(fixture.returnEntered, completedAfterReturn.map(_ => ()))))
          returnsBefore = fixture.returns
          _            <- ZIO.succeed(fixture.releaseReturn())
          outcome      <- ZIO.fromFuture(_ => read).either
          afterReturn  <- ZIO.fromFuture(_ => completedAfterReturn)
          _            <- ZIO.fromFuture(_ => input.close())
        } yield assertTrue(
          afterReturn,
          returnsBefore == 1,
          outcome.left.exists {
            case error: StreamError => error.value == ByteStreamFailure.Failed("boom")
            case _                  => false
          },
          fixture.pulls == 1,
          fixture.returns == 1
        )
      },
      test("host stdin closure cancels a custom input source exactly once") {
        val blocked = Promise[Unit]()
        var cancels = 0
        val input   = new ToolInputStream {
          override val stream: Stream[ByteStreamFailure, Byte] = Stream.unfoldAsync(()) { _ =>
            val waiting: Async[Unit] = Async.fromFuture(blocked.future)
            waiting.map(_ => Option.empty[(Byte, Unit)])
          }(using JvmType.Infer.byte)
          override def cancel(): Future[Unit] = {
            cancels += 1
            blocked.trySuccess(())
            Future.successful(())
          }
        }
        val writer = js.Dynamic
          .literal(
            "write"  -> ((_: js.typedarray.Uint8Array) => js.Promise.resolve(())).asInstanceOf[js.Function1[?, ?]],
            "finish" -> (() => js.Promise.resolve(())).asInstanceOf[js.Function0[?]],
            "fail"   -> ((_: js.Any) => js.Promise.resolve(())).asInstanceOf[js.Function1[?, ?]]
          )
          .asInstanceOf[ToolHostApi.RawToolStdinWriter]
        val closed = js.Dynamic
          .literal("wait" -> js.Any.fromFunction0(() => js.Promise.resolve(())))
          .asInstanceOf[ToolHostApi.RawToolStdinClosed]

        new JsToolRpcTransport(null).pump(input, writer, closed)
        ZIO.yieldNow.repeatN(10).as(assertTrue(cancels == 1))
      }
    )
}
