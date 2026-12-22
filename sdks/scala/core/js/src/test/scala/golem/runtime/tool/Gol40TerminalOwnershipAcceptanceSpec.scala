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

import golem.FutureInterop
import golem.host.SchemaWireInterop
import golem.host.js.schema.JsTypedSchemaValue
import golem.host.js.tool.JsInvocationResult
import golem.runtime.tool.client.{JsToolRpcTransport, JsWireToolRpcTransport}
import golem.runtime.tool.host.ToolHostApi
import golem.schema.{AgentStream, IntoSchema}
import golem.schema.wire.SchemaWire
import golem.tool.{ToolResultDetached, ToolRpcFailure, WireToolRpcFailure}
import zio.ZIO
import zio.blocks.async.*
import zio.test.*

import scala.concurrent.{Future, Promise}
import scala.scalajs.js

object Gol40TerminalOwnershipAcceptanceSpec extends ZIOSpecDefault {
  private implicit val ec: scala.concurrent.ExecutionContext = golem.tool.ToolInvokerRuntime.executionContext

  private final class Fixture(deferEncoding: Boolean = false, failure: Option[Throwable] = None) {
    var cancellations       = 0
    var readerCancellations = 0
    var targetDrops         = 0
    val importing           = Promise[Unit]()
    val abandoned           = Promise[Unit]()
    val encoded             = Promise[JsTypedSchemaValue]()
    val owner               = Promise[JsInvocationResult]()
    private val input       = SchemaWire.typedSchemaValueToWit(IntoSchema[String].toTyped("input"))
    val jsInput             = SchemaWireInterop.typedToJs(input)
    if (!deferEncoding) encoded.success(jsInput)
    private val rpc = js.Dynamic.literal(
      "invokeAndAwait" -> js.Any.fromFunction5 { (_: js.Any, _: js.Any, _: js.Any, _: js.Any, _: js.Any) =>
        val native = js.Dynamic.global.__golemImportAbort
        val signal = native.current
        signal.addEventListener("abort", js.Any.fromFunction0(() => cancellations += 1))
        importing.trySuccess(())
        native.invoke(js.Any.fromFunction0(() => FutureInterop.toPromise(failure.fold(owner.future)(Future.failed))))
      }
    )
    private var outputs                                                          = 0
    private def output(): (ToolHostApi.RawToolOutput, ToolHostApi.RawByteStream) = {
      outputs += 1
      val bytes    = if (outputs == 1) js.Array[Short](7, 11) else js.Array[Short](42, 43, 44)
      var ended    = false
      val done     = js.Dynamic.literal("done" -> true, "value" -> js.undefined)
      val iterator = js.Dynamic.literal(
        "next" -> js.Any.fromFunction0 { () =>
          val next =
            if (ended) done
            else
              js.Dynamic.literal(
                "done"  -> false,
                "value" -> js.Dynamic.literal("tag" -> "ok", "val" -> js.typedarray.Uint8Array.from(bytes))
              )
          ended = true
          js.Promise.resolve(next)
        },
        "return" -> js.Any.fromFunction0 { () =>
          readerCancellations += 1
          ended = true
          js.Promise.resolve(done)
        }
      )
      val stream = js.Dynamic.literal()
      js.Dynamic.global.Reflect.set(stream, js.Symbol.asyncIterator, js.Any.fromFunction0(() => iterator))
      val target = js.Dynamic.literal()
      js.Dynamic.global.Reflect.set(
        target,
        js.Dynamic.global.Symbol.selectDynamic("dispose"),
        js.Any.fromFunction0 { () =>
          targetDrops += 1
          if (targetDrops == 2) abandoned.trySuccess(())
          ()
        }
      )
      (target.asInstanceOf[ToolHostApi.RawToolOutput], stream.asInstanceOf[ToolHostApi.RawByteStream])
    }
    val started =
      new JsWireToolRpcTransport(
        rpc.asInstanceOf[ToolHostApi.RawToolRpc],
        _ => encoded.future,
        () => Future.successful(output())
      )
        .start(Nil, input, None, stdout = true, stderr = true)
        .toOption
        .get
    def finish(): Unit = { owner.success(JsInvocationResult(js.undefined)); () }
    def admit(): Unit  = { encoded.success(jsInput); () }
  }

  override def spec = suite("native tool terminal ownership")(
    test("model transport eagerly imports with a narrow signal and preserves explicit cancellation") {
      val entered = Promise[Unit]()
      var aborted = 0
      val owner   = Promise[JsInvocationResult]()
      val native  = js.Dynamic.global.__golemImportAbort
      val rpc     = js.Dynamic.literal(
        "invokeAndAwait" -> js.Any.fromFunction5 { (_: js.Any, _: js.Any, _: js.Any, _: js.Any, _: js.Any) =>
          native.current.addEventListener("abort", js.Any.fromFunction0(() => aborted += 1))
          entered.trySuccess(())
          native.invoke(js.Any.fromFunction0(() => FutureInterop.toPromise(owner.future)))
        }
      )
      val started = new JsToolRpcTransport(rpc.asInstanceOf[ToolHostApi.RawToolRpc])
        .start(Nil, IntoSchema[String].toTyped("input"), None, stdout = false, stderr = false)
        .toOption
        .get
      val narrow = js.isUndefined(native.current)
      for {
        _      <- ZIO.fromFuture(_ => entered.future)
        _       = started.cancel()
        result <- ZIO.fromFuture(_ => started.result)
        _       = owner.success(JsInvocationResult(js.undefined))
      } yield assertTrue(narrow, result == Left(ToolRpcFailure.Cancelled("tool invocation cancelled")), aborted == 1)
    },
    test("explicit cancellation aborts the import, not independent output readers") {
      val fixture = new Fixture()
      for {
        _      <- ZIO.fromFuture(_ => fixture.importing.future)
        _       = fixture.started.cancel()
        result <- ZIO.fromFuture(_ => fixture.started.result)
        _       = fixture.finish()
      } yield assertTrue(
        result == Left(WireToolRpcFailure.Cancelled("tool invocation cancelled")),
        fixture.cancellations == 1,
        fixture.readerCancellations == 0
      )
    },
    test("reader cancellation leaves the structured result and sibling reader independent") {
      val fixture = new Fixture()
      for {
        _       <- ZIO.fromFuture(_ => fixture.started.stdout.get.cancel())
        sibling <- ZIO.fromFuture(_ => fixture.started.stderr.get.stream.runCollectAsync.toFuture)
        _        = fixture.finish()
        result  <- ZIO.fromFuture(_ => fixture.started.result)
      } yield assertTrue(
        result.isRight,
        sibling.toOption.get.toList == List[Byte](42, 43, 44),
        fixture.cancellations == 0,
        fixture.readerCancellations == 2
      )
    },
    test("detach does not abort and explicit cancellation remains possible after detach") {
      val fixture = new Fixture()
      for {
        _     <- ZIO.fromFuture(_ => fixture.importing.future)
        _      = fixture.started.detach()
        error <- ZIO.fromFuture(_ => fixture.started.result.failed)
        _     <- ZIO.yieldNow.repeatN(5)
        before = fixture.cancellations
        _      = fixture.started.cancel()
        _      = fixture.finish()
      } yield assertTrue(
        error.isInstanceOf[ToolResultDetached],
        before == 0,
        fixture.cancellations == 1,
        fixture.readerCancellations == 0
      )
    },
    test("detach before encoding still starts the native import eagerly after encoding") {
      val fixture = new Fixture(deferEncoding = true)
      fixture.started.detach()
      for {
        error <- ZIO.fromFuture(_ => fixture.started.result.failed)
        _      = fixture.admit()
        _     <- ZIO.fromFuture(_ => fixture.importing.future)
        _      = fixture.finish()
      } yield assertTrue(error.isInstanceOf[ToolResultDetached], fixture.cancellations == 0, fixture.targetDrops == 0)
    },
    test("cancellation before encoding prevents import and releases unused targets, with or without detach") {
      ZIO
        .foreach(List(false, true)) { detach =>
          val fixture = new Fixture(deferEncoding = true)
          fixture.started.cancel()
          if (detach) fixture.started.detach()
          fixture.admit()
          for {
            _      <- ZIO.fromFuture(_ => fixture.abandoned.future)
            result <- ZIO.fromFuture(_ => fixture.started.result).either
          } yield assertTrue(
            !fixture.importing.isCompleted,
            fixture.targetDrops == 2,
            fixture.cancellations == 0,
            if (detach) result.left.exists(_.isInstanceOf[ToolResultDetached])
            else result == Right(Left(WireToolRpcFailure.Cancelled("tool invocation cancelled")))
          )
        }
        .map(_.reduce(_ && _))
    },
    test("cancel before import releases lowered structured input streams") {
      val gate     = Promise[Unit]()
      val released = Promise[Unit]()
      var imports  = 0
      val source   = AgentStream
        .fromPull[String](() => Future.successful(None), () => { released.trySuccess(()); Future.successful(()) })
      val input = SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(source))
      val rpc   = js.Dynamic.literal("invokeAndAwait" -> js.Any.fromFunction5 {
        (_: js.Any, _: js.Any, _: js.Any, _: js.Any, _: js.Any) =>
          imports += 1
          js.Promise.resolve(JsInvocationResult(js.undefined))
      })
      val transport = new JsWireToolRpcTransport(
        rpc.asInstanceOf[ToolHostApi.RawToolRpc],
        value => SchemaWireInterop.typedToJsAsync(value).flatMap(encoded => gate.future.map(_ => encoded))
      )
      val started = transport.start(Nil, input, None, stdout = false, stderr = false).toOption.get
      started.cancel()
      gate.success(())
      for {
        result <- ZIO.fromFuture(_ => started.result)
        _      <- ZIO.fromFuture(_ => released.future)
      } yield assertTrue(result == Left(WireToolRpcFailure.Cancelled("tool invocation cancelled")), imports == 0)
    },
    test("encoding failure cleans endpoints without replacing an earlier detach terminal") {
      val fixture = new Fixture(deferEncoding = true)
      fixture.started.detach()
      for {
        error <- ZIO.fromFuture(_ => fixture.started.result.failed)
        _      = fixture.encoded.failure(new IllegalArgumentException("bad encoding"))
        _     <- ZIO.fromFuture(_ => fixture.abandoned.future)
        after <- ZIO.fromFuture(_ => fixture.started.result.failed)
      } yield assertTrue(error eq after, fixture.readerCancellations == 2, !fixture.importing.isCompleted)
    },
    test("completed terminal is immutable under cancellation and detach") {
      val fixture = new Fixture()
      fixture.finish()
      for {
        result <- ZIO.fromFuture(_ => fixture.started.result)
        _       = fixture.started.cancel()
        _       = fixture.started.detach()
        after  <- ZIO.fromFuture(_ => fixture.started.result)
      } yield assertTrue(result == after, result.isRight, fixture.cancellations == 0)
    },
    test("foreign cancellation remains a failed Future, while decode and ordinary failures are protocol errors") {
      val malformed = SchemaWireInterop.typedToJs(SchemaWire.typedSchemaValueToWit(IntoSchema[String].toTyped("hello")))
      malformed.value.valueNodes(0).asInstanceOf[js.Dynamic].updateDynamic("tag")("not-a-schema-value")
      ZIO
        .foreach(List("invoke", "decode", "cancel")) { mode =>
          val error =
            if (mode == "cancel") new java.util.concurrent.CancellationException("real cancel")
            else new IllegalArgumentException("invoke failed")
          val fixture = new Fixture(failure = if (mode == "decode") None else Some(error))
          if (mode == "decode") fixture.owner.success(JsInvocationResult(malformed))
          ZIO.fromFuture(_ => fixture.started.result).either.map { result =>
            assertTrue(
              if (mode == "cancel") result == Left(error)
              else result.toOption.exists(_.left.exists(_.isInstanceOf[WireToolRpcFailure.ProtocolError]))
            )
          }
        }
        .map(_.reduce(_ && _))
    },
    test("late result capabilities are released after detach, while delivered capabilities stay caller-owned") {
      ZIO
        .foreach(List(true, false)) { detach =>
          val fixture  = new Fixture()
          var releases = 0
          val released = Promise[Unit]()
          val source   = AgentStream.fromPull[String](
            () => Future.successful(None),
            () => { releases += 1; released.trySuccess(()); Future.successful(()) }
          )
          val typed = SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(source))
          for {
            encoded <- ZIO.fromFuture(_ => SchemaWireInterop.typedToJsAsync(typed))
            _       <- ZIO.fromFuture(_ => fixture.importing.future)
            _        = if (detach) fixture.started.detach()
            _        = fixture.owner.success(JsInvocationResult(encoded))
            result  <- ZIO.fromFuture(_ => fixture.started.result).either
            _       <- if (detach) ZIO.unit
                 else
                   ZIO.succeed {
                     SchemaWire.releaseOwned(
                       SchemaWire.typedSchemaValueFromWit(result.toOption.get.toOption.get.result.get).value
                     )
                   }
            _ <- ZIO.fromFuture(_ => released.future)
          } yield assertTrue(releases == 1, fixture.cancellations == 0, fixture.readerCancellations == 0)
        }
        .map(_.reduce(_ && _))
    }
  ) @@ TestAspect.timeout(zio.Duration.fromSeconds(20))
}
