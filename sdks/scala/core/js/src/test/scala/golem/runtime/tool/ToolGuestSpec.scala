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

import golem.host.SchemaWireInterop
import golem.host.js.schema.JsTypedSchemaValue
import golem.host.js.tool.{JsInvocationResult, JsTool}
import golem.runtime.guest.Guest
import golem.runtime.tool.host.ToolHostApi
import golem.schema.{AgentStream, IntoSchema, SchemaValue, TypedSchemaValue}
import golem.schema.wire.{SchemaWire, WitTypedSchemaValue}
import golem.tool._
import golem.tool.wire.{WitCustomToolError, WitToolError}
import golem.FutureInterop
import zio.test._
import zio.ZIO

import scala.concurrent.{Future, Promise}
import scala.scalajs.js

/**
 * Drives the tool registry through the exported `golemTool010Guest` object,
 * i.e. the `golem:tool/guest@0.1.0` boundary: discover / get / invoke with
 * JS-encoded tools, inputs, results, and `tool-error` rejections.
 */
object ToolGuestSpec extends ZIOSpecDefault {
  import ToolTestFixtures._

  private def guest: js.Dynamic = Guest.golemTool010Guest

  private val accountId                    = java.util.UUID.fromString("3f2a1b0c-9d8e-4f7a-b6c5-d4e3f2a1b0c9")
  private val accountPrincipal: js.Dynamic = js.Dynamic.literal(
    "tag" -> "account",
    "val" -> js.Dynamic.literal(
      "pair"           -> js.Dynamic.literal("issuer" -> "golem", "subject" -> s"account:$accountId"),
      "accountId"      -> js.Dynamic.literal("uuid" -> golem.host.js.JsUuid.fromUuid(accountId)),
      "authentication" -> "api-token"
    )
  )

  /** An absent `stdin` parameter, pre-typed for `js.Dynamic` application. */
  private val noStdin: js.Any  = js.undefined.asInstanceOf[js.Any]
  private val noStdout: js.Any = js.undefined.asInstanceOf[js.Any]
  private val noStderr: js.Any = js.undefined.asInstanceOf[js.Any]

  private def typed(s: String): WitTypedSchemaValue =
    SchemaWire.typedSchemaValueToWit(TypedSchemaValue(strGraph, SchemaValue.StringValue(s)))

  private def fromPromise[A](p: js.Promise[A]): ZIO[Any, Throwable, A] =
    ZIO.fromFuture(implicit ec => FutureInterop.fromPromise(p))

  /**
   * Runs the promise, expecting a rejection carrying a `{ tag, val }`
   * tool-error.
   */
  private def rejectionOf[A](p: js.Promise[A]): ZIO[Any, Nothing, js.Dynamic] =
    fromPromise(p).flip.orDieWith(_ => new RuntimeException("expected the promise to be rejected")).map {
      case js.JavaScriptException(e) => e.asInstanceOf[js.Dynamic]
      case other                     => throw other
    }

  // --- Fixture registrations (once per module) -------------------------------

  private lazy val discoverToolsRegistered: Unit = {
    ToolRegistry.register(leafTool("guest-zeta"))
    ToolRegistry.register(leafTool("guest-alpha"))
  }

  private final class Captured {
    var commandPath: List[String] = Nil
    var caller: String            = ""
    var stdinPresent: Boolean     = true
  }

  private lazy val echoCaptured: Captured = {
    val captured                          = new Captured
    val invoker: ToolRegistry.ToolInvoker = (path, input, stdin, _, _, context) => {
      captured.commandPath = path
      captured.caller = context.caller.immediate.toString
      captured.stdinPresent = stdin.isDefined
      Future.successful(Right(ToolInvocationResult(Some(input))))
    }
    ToolRegistry.registerInvoker(echoTool("guest-echo"), invoker)
    captured
  }

  private lazy val failingRegistered: Unit = {
    val invoker: ToolRegistry.ToolInvoker = (_, _, _, _, _, _) =>
      Future.successful(Left(WitToolError.CustomError(WitCustomToolError("failure", typed("boom")))))
    ToolRegistry.registerInvoker(echoTool("guest-failing"), invoker)
  }

  private lazy val definitionOnlyRegistered: Unit =
    ToolRegistry.register(leafTool("guest-definition-only"))

  private def stdoutTool(name: String): ExtendedToolType =
    ExtendedToolType(
      "0.1.0",
      Vector(
        ExtendedCommandNode(
          name,
          Nil,
          doc(""),
          ExtendedGlobals.empty,
          Nil,
          Some(
            ExtendedCommandBody(
              ExtendedPositionals.empty,
              Nil,
              Nil,
              Nil,
              None,
              Some(StreamSpec(doc(""), Nil, required = true)),
              None,
              None,
              List(
                ExtendedErrorCase("failure", doc("failure"), ErrorKind.RuntimeError, 1, Some(strGraph)),
                ExtendedErrorCase("invalid-request", doc("invalid request"), ErrorKind.UsageError, 2, Some(strGraph))
              ),
              None
            )
          )
        )
      )
    )

  private def dualOutputTool(name: String): ExtendedToolType = {
    val base = stdoutTool(name)
    base.copy(commands =
      base.commands.map(node =>
        node.copy(body = node.body.map(_.copy(stderr = Some(StreamSpec(doc(""), Nil, required = true)))))
      )
    )
  }

  private def lifecycleInvoker(
    tool: ExtendedToolType,
    stdoutBytes: Array[Byte],
    stderrBytes: Array[Byte],
    stdoutFailure: Option[ByteStreamFailure],
    outcome: Either[ToolInvokeError[TypedSchemaValue], Unit]
  ): ToolRegistry.ToolInvoker = {
    val handle = ToolImplementationHandle(
      _ => Right(tool),
      List(
        ToolMethodBinding(
          tool.commands.head.name,
          Nil,
          ctx =>
            ToolInvokerRuntime.decodeArgs(ctx, List(ToolParamDecoder.StdoutParam, ToolParamDecoder.StderrParam)) match {
              case Left(error)                   => Future.successful(Left(error))
              case Right((args, stdout, stderr)) =>
                val out = args(0).asInstanceOf[ToolOutputStream]
                val err = args(1).asInstanceOf[ToolOutputStream]
                out
                  .write(stdoutBytes)
                  .flatMap {
                    case Left(error) => Future.failed(new IllegalStateException(error.toString))
                    case Right(_)    =>
                      err
                        .write(stderrBytes)
                        .flatMap {
                          case Left(error) => Future.failed(new IllegalStateException(error.toString))
                          case Right(_)    =>
                            val terminal =
                              stdoutFailure.fold(Future.successful(Right(()): Either[StreamWriteError, Unit]))(out.fail)
                            terminal.flatMap {
                              case Left(error) => Future.failed(new IllegalStateException(error.toString))
                              case Right(_)    =>
                                outcome match {
                                  case Left(error) => Future.successful(Left(error))
                                  case Right(_)    => Future.successful(ToolInvokerRuntime.encodeUnit(stdout, stderr))
                                }
                            }(ToolInvokerRuntime.executionContext)
                        }(ToolInvokerRuntime.executionContext)
                  }(ToolInvokerRuntime.executionContext)
            }
        )
      ),
      Nil
    )
    ToolImplementationRuntime.adaptHandler(tool, handle)
  }

  private def stdoutInvoker(
    tool: ExtendedToolType,
    outcome: Either[ToolInvokeError[TypedSchemaValue], ToolInvokeResult]
  ): ToolRegistry.ToolInvoker = {
    val handle = ToolImplementationHandle(
      _ => Right(tool),
      List(ToolMethodBinding(tool.commands.head.name, Nil, _ => Future.successful(outcome))),
      Nil
    )
    ToolImplementationRuntime.adaptHandler(tool, handle)
  }

  private def attachmentTool(name: String): ExtendedToolType =
    stdoutTool(name).copy(commands = stdoutTool(name).commands.map { node =>
      node.copy(body = node.body.map(_.copy(stdin = Some(StreamSpec(doc(""), Nil, required = true)))))
    })

  private def attachmentInvoker(tool: ExtendedToolType): ToolRegistry.ToolInvoker = {
    val handle = ToolImplementationHandle(
      _ => Right(tool),
      List(
        ToolMethodBinding(
          tool.commands.head.name,
          Nil,
          ctx =>
            ToolInvokerRuntime.decodeArgs(
              ctx,
              List(ToolParamDecoder.StdinParam, ToolParamDecoder.StdoutParam)
            ) match {
              case Left(error)                            => Future.successful(Left(error))
              case Right((_, stdoutHandle, stderrHandle)) =>
                Future.successful(ToolInvokerRuntime.encodeUnit(stdoutHandle, stderrHandle))
            }
        )
      ),
      Nil
    )
    ToolImplementationRuntime.adaptHandler(tool, handle)
  }

  private def emptyInput(tool: ExtendedToolType): WitTypedSchemaValue =
    SchemaWire.typedSchemaValueToWit(
      TypedSchemaValue(
        tool.canonicalInputRecordSchema(0).toOption.get,
        SchemaValue.RecordValue(Nil)
      )
    )

  private final case class InvocationAttachments(
    stdin: ToolHostApi.RawByteStream,
    stdout: ToolHostApi.RawToolOutputWriter,
    stdinCloses: () => Int,
    stdoutBytes: () => List[Byte],
    stdoutTerminal: () => Option[String],
    stdoutFinishes: () => Int,
    stdoutFailures: () => Int,
    stdoutDisposals: () => Int
  )

  private def invocationAttachments(
    cleanupFails: Boolean = false,
    disposeFails: Boolean = false
  ): InvocationAttachments = {
    var stdinCloses                                 = 0
    var stdoutBytes                                 = List.empty[Byte]
    var stdoutTerminal                              = Option.empty[String]
    var stdoutFinishes                              = 0
    var stdoutFailures                              = 0
    var stdoutDisposals                             = 0
    val done                                        = js.Dynamic.literal("done" -> true, "value" -> js.undefined)
    def resolved(value: js.Any): js.Promise[js.Any] =
      js.Dynamic.global.Promise.resolve(value).asInstanceOf[js.Promise[js.Any]]
    def cleanup(value: js.Any): js.Promise[js.Any] =
      if (cleanupFails) js.Promise.reject(new RuntimeException("cleanup failed")).asInstanceOf[js.Promise[js.Any]]
      else resolved(value)
    val iterator = js.Dynamic.literal(
      "next" -> js.Any.fromFunction0(() => resolved(done.asInstanceOf[js.Any]))
    )
    iterator.updateDynamic("return")(
      js.Any.fromFunction0 { () =>
        stdinCloses += 1
        cleanup(done.asInstanceOf[js.Any])
      }
    )
    val rawStdin = js.Dynamic.literal()
    js.Dynamic.global.Reflect.set(
      rawStdin,
      js.Symbol.asyncIterator,
      js.Any.fromFunction0(() => iterator)
    )
    val rawStdout = js.Dynamic.literal(
      "write" -> js.Any.fromFunction1 { (bytes: js.typedarray.Uint8Array) =>
        stdoutBytes = stdoutBytes ++ bytes.toArray.map(_.toByte)
        js.Promise.resolve[Unit](())
      },
      "finish" -> js.Any.fromFunction0 { () =>
        stdoutFinishes += 1
        stdoutTerminal = Some("ended")
        cleanup(js.undefined)
      },
      "fail" -> js.Any.fromFunction1 { (reason: js.Dynamic) =>
        stdoutFailures += 1
        stdoutTerminal = Some(s"failed:${reason.tag.asInstanceOf[String]}")
        cleanup(js.undefined)
      }
    )
    js.Dynamic.global.Reflect.set(
      rawStdout,
      js.Dynamic.global.Symbol.selectDynamic("dispose"),
      js.Any.fromFunction0 { () =>
        stdoutDisposals += 1
        if (disposeFails) throw new RuntimeException("dispose failed")
      }
    )
    InvocationAttachments(
      rawStdin.asInstanceOf[ToolHostApi.RawByteStream],
      rawStdout.asInstanceOf[ToolHostApi.RawToolOutputWriter],
      () => stdinCloses,
      () => stdoutBytes,
      () => stdoutTerminal,
      () => stdoutFinishes,
      () => stdoutFailures,
      () => stdoutDisposals
    )
  }

  private def invokeAtGuest(
    toolName: String,
    input: js.Any,
    stdin: Option[ToolHostApi.RawByteStream],
    stdout: Option[ToolHostApi.RawToolOutputWriter],
    stderr: Option[ToolHostApi.RawToolOutputWriter] = None,
    commandPath: js.Array[String] = js.Array[String]()
  ): js.Promise[JsInvocationResult] =
    guest
      .invoke(
        toolName,
        commandPath,
        input,
        stdin.fold[js.Any](js.undefined)(_.asInstanceOf[js.Any]),
        stdout.fold[js.Any](js.undefined)(_.asInstanceOf[js.Any]),
        stderr.fold[js.Any](js.undefined)(_.asInstanceOf[js.Any])
      )
      .asInstanceOf[js.Promise[JsInvocationResult]]

  private def encodedInput(input: WitTypedSchemaValue): js.Any =
    SchemaWireInterop.typedToJs(input).asInstanceOf[js.Any]

  def spec: Spec[Any, Any] = suite("ToolGuestSpec")(
    test("tool exports classify request-associated cancellation after handler cleanup") {
      ZIO
        .foreach(List("cancelled", "abort-error", "completed", "failed")) { outcome =>
          ZIO.fromFuture { _ =>
            implicit val ec                = golem.concurrent.GolemExecutionContext.global
            val request                    = Promise[Unit]()
            val started                    = Promise[Unit]()
            val global                     = js.Dynamic.global.globalThis
            val previous                   = global.selectDynamic("__golemScalaTestHost")
            val read: js.Function0[js.Any] = () => {
              val weak: js.Function0[js.Promise[Unit]] = () => FutureInterop.toPromise(request.future)
              js.Dynamic.literal(weak = weak)
            }
            global.updateDynamic("__golemScalaTestHost")(
              js.Dynamic.global.Object
                .assign(js.Dynamic.literal(), previous, js.Dynamic.literal(cancelRequested = read))
            )
            val attachments = invocationAttachments()
            val tool        = stdoutTool(s"guest-cancellation-$outcome")
            var cleaned     = false
            ToolRegistry.registerInvoker(
              tool,
              (_, _, _, _, _, context) => {
                val delivered = Promise[Unit]()
                context.signal.onAbort { () => delivered.trySuccess(()); () }
                started.success(())
                delivered.future.flatMap { _ =>
                  outcome match {
                    case "completed"   => Future.successful(Right(ToolInvocationResult(None)))
                    case "failed"      => Future.failed(new IllegalStateException("unrelated failure"))
                    case "abort-error" =>
                      Future.failed(js.JavaScriptException(js.Dynamic.literal(name = "AbortError")))
                    case _ => Future.failed(context.signal.reason)
                  }
                }.andThen { case _ => cleaned = true }
              }
            )
            val pending = FutureInterop.fromPromise(
              invokeAtGuest(tool.toolName, encodedInput(emptyInput(tool)), None, Some(attachments.stdout))
            )
            started.future.foreach(_ => request.success(()))
            pending.transform { result =>
              global.updateDynamic("__golemScalaTestHost")(previous)
              val cancelled = result.failed.toOption.exists {
                case js.JavaScriptException(error) =>
                  error.asInstanceOf[js.Dynamic].selectDynamic("tag").asInstanceOf[Any] == "cancelled"
                case _ => false
              }
              scala.util.Success(
                assertTrue(
                  cleaned,
                  result.isSuccess == (outcome == "completed"),
                  cancelled == (outcome == "cancelled" || outcome == "abort-error"),
                  attachments.stdoutFinishes() + attachments.stdoutFailures() == 1
                )
              )
            }
          }
        }
        .map(results => results.reduce(_ && _))
    },
    test("raw disposal failure preserves rejection and still releases stdin") {
      val attachments = invocationAttachments(disposeFails = true)
      rejectionOf(
        invokeAtGuest(
          "unknown-dispose-failure",
          encodedInput(typed("x")),
          Some(attachments.stdin),
          Some(attachments.stdout)
        )
      ).map { error =>
        assertTrue(
          error.tag.asInstanceOf[String] == "invalid-tool-name",
          attachments.stdinCloses() == 1,
          attachments.stdoutFinishes() == 0,
          attachments.stdoutDisposals() == 1
        )
      }
    },
    test("validates stdout against the selected aliased body before injection") {
      val cases = List(
        (None, false, true),
        (None, true, false),
        (Some(true), false, false),
        (Some(true), true, true),
        (Some(false), false, true),
        (Some(false), true, true)
      )
      ZIO
        .foreach(cases.zipWithIndex) { case ((required, supplied, accepted), index) =>
          val base  = stdoutTool(s"guest-stdout-matrix-$index")
          val child = base.commands.head.copy(
            name = "child",
            aliases = List("c"),
            body = base.commands.head.body.map(_.copy(stdout = required.map(r => StreamSpec(doc("output"), Nil, r))))
          )
          val tool        = base.copy(commands = Vector(base.commands.head.copy(subcommands = List(1)), child))
          val attachments = invocationAttachments()
          var calls       = 0
          var injected    = Option.empty[ToolOutputStream]
          ToolRegistry.registerInvoker(
            tool,
            (_, _, _, out, _, _) => {
              calls += 1
              injected = out
              Future.successful(Right(ToolInvocationResult(None)))
            }
          )
          fromPromise(
            invokeAtGuest(
              tool.toolName,
              encodedInput(emptyInput(base)),
              None,
              Option.when(supplied)(attachments.stdout),
              commandPath = js.Array("c")
            )
          ).either.map { outcome =>
            val lookedUp     = golem.host.ToolWireInterop.toolFromJs(guest.getTool(tool.toolName).asInstanceOf[JsTool])
            val errorIsTyped = outcome.left.toOption.exists {
              case js.JavaScriptException(value) =>
                value.asInstanceOf[js.Dynamic].tag.asInstanceOf[String] == "invalid-input"
              case _ => false
            }
            assertTrue(
              outcome.isRight == accepted,
              lookedUp == tool.toTool,
              accepted || errorIsTyped,
              calls == (if (accepted) 1 else 0),
              injected.isDefined == (accepted && supplied),
              injected.forall(_.asInstanceOf[JsToolOutputStream].underlying eq attachments.stdout),
              attachments.stdoutFinishes() == (if (accepted && supplied) 1 else 0),
              attachments.stdoutDisposals() == (if (supplied) 1 else 0)
            )
          }
        }
        .map(results => results.reduce(_ && _))
    },
    test("discover_tools_returns_registered_tools_sorted_by_name") {
      discoverToolsRegistered
      val tools = guest.discoverTools().asInstanceOf[js.Array[JsTool]]
      val names = tools.toList.map(t => ToolWireInteropAccess.rootName(t))
      assertTrue(
        names.contains("guest-alpha"),
        names.contains("guest-zeta"),
        names == names.sorted,
        names.indexOf("guest-alpha") < names.indexOf("guest-zeta")
      )
    },
    test("get_tool_returns_the_wire_descriptor") {
      discoverToolsRegistered
      val tool = guest.getTool("guest-alpha").asInstanceOf[JsTool]
      assertTrue(
        golem.host.ToolWireInterop.toolFromJs(tool) == leafTool("guest-alpha").toTool
      )
    },
    test("get_tool_rejects_unknown_names_with_invalid_tool_name") {
      val err =
        try {
          guest.getTool("guest-nope")
          throw new RuntimeException("expected getTool to throw")
        } catch {
          case js.JavaScriptException(error) => error.asInstanceOf[js.Dynamic]
        }
      assertTrue(
        err.tag.asInstanceOf[String] == "invalid-tool-name",
        err.selectDynamic("val").asInstanceOf[String] == "guest-nope"
      )
    },
    test("invoke_dispatches_to_the_registered_invoker_and_roundtrips_the_result") {
      val captured = echoCaptured
      val input    = SchemaWireInterop.typedToJs(typed("hello"))
      for {
        res <- fromPromise(
                 withImmediateCaller(accountPrincipal) {
                   guest
                     .invoke("guest-echo", js.Array[String](), input, noStdin, noStdout, noStderr)
                     .asInstanceOf[js.Promise[JsInvocationResult]]
                 }
               )
        result = res.result.toOption.map(SchemaWireInterop.typedFromJs)
      } yield assertTrue(
        result.contains(typed("hello")),
        captured.commandPath == Nil,
        captured.caller == s"""account ("golem","account:$accountId")""",
        !captured.stdinPresent
      )
    },
    test("invoke_passes_the_command_path_to_the_invoker") {
      var captured = List.empty[String]
      val root     = echoTool("guest-nested").commands.head.copy(subcommands = List(1), body = None)
      val child    = echoTool("leaf").commands.head.copy(aliases = List("l"))
      ToolRegistry.registerInvoker(
        ExtendedToolType("0.1.0", Vector(root, child)),
        (path, input, _, _, _, _) => {
          captured = path
          Future.successful(Right(ToolInvocationResult(Some(input))))
        }
      )
      val input = SchemaWireInterop.typedToJs(typed("deep"))
      for {
        _ <- fromPromise(
               guest
                 .invoke("guest-nested", js.Array("l"), input, noStdin, noStdout, noStderr)
                 .asInstanceOf[js.Promise[JsInvocationResult]]
             )
      } yield assertTrue(captured == List("l"))
    },
    test("invoke_rejects_unknown_tools_with_invalid_tool_name") {
      val input = SchemaWireInterop.typedToJs(typed("x"))
      for {
        err <- rejectionOf(
                 guest
                   .invoke("guest-nope", js.Array[String](), input, noStdin, noStdout, noStderr)
                   .asInstanceOf[js.Promise[JsInvocationResult]]
               )
      } yield assertTrue(
        err.tag.asInstanceOf[String] == "invalid-tool-name",
        err.selectDynamic("val").asInstanceOf[String] == "guest-nope"
      )
    },
    test("early invalid-tool rejection closes stdin and disposes raw stdout") {
      val attachments = invocationAttachments()
      for {
        err <- rejectionOf(
                 invokeAtGuest(
                   "guest-nope-with-attachments",
                   encodedInput(typed("x")),
                   Some(attachments.stdin),
                   Some(attachments.stdout)
                 )
               )
      } yield assertTrue(
        err.tag.asInstanceOf[String] == "invalid-tool-name",
        attachments.stdinCloses() == 1,
        attachments.stdoutFinishes() == 0,
        attachments.stdoutDisposals() == 1
      )
    },
    test("early invalid-tool rejection closes schema streams carried by input") {
      val into   = IntoSchema[AgentStream[String]]
      var closes = 0
      val source = AgentStream.fromPull[String](
        () => Future.successful(None),
        () => {
          closes += 1
          Future.successful(())
        }
      )
      val input = SchemaWire.typedSchemaValueToWit(into.toTyped(source))
      ZIO.fromFuture { implicit ec =>
        for {
          value  <- SchemaWireInterop.valueTreeToJsAsync(input.value)
          encoded = JsTypedSchemaValue(SchemaWireInterop.graphToJs(input.graph), value)
          error  <- FutureInterop
                     .fromPromise(
                       invokeAtGuest("guest-nope-with-stream-input", encoded, None, None)
                     )
                     .failed
        } yield assertTrue(
          error.isInstanceOf[js.JavaScriptException],
          closes == 1
        )
      }
    },
    test("invalid command-path rejection closes invocation attachments") {
      val tool        = stdoutTool("guest-invalid-command-path")
      val attachments = invocationAttachments()
      ToolRegistry.registerInvoker(tool, stdoutInvoker(tool, Right(ToolInvokeResult(None))))
      for {
        error <- rejectionOf(
                   invokeAtGuest(
                     tool.toolName,
                     encodedInput(emptyInput(tool)),
                     Some(attachments.stdin),
                     Some(attachments.stdout),
                     commandPath = js.Array("missing")
                   )
                 )
      } yield assertTrue(
        error.tag.asInstanceOf[String] == "invalid-command-path",
        attachments.stdinCloses() == 1,
        attachments.stdoutFinishes() == 0,
        attachments.stdoutDisposals() == 1
      )
    },
    test("invoke_rejects_definition_only_tools_with_invalid_tool_name") {
      definitionOnlyRegistered
      val input = SchemaWireInterop.typedToJs(typed("x"))
      for {
        err <- rejectionOf(
                 guest
                   .invoke("guest-definition-only", js.Array[String](), input, noStdin, noStdout, noStderr)
                   .asInstanceOf[js.Promise[JsInvocationResult]]
               )
      } yield assertTrue(err.tag.asInstanceOf[String] == "invalid-tool-name")
    },
    test("invoke_encodes_custom_errors_as_typed_schema_values") {
      failingRegistered
      val input = SchemaWireInterop.typedToJs(typed("x"))
      for {
        err <- rejectionOf(
                 guest
                   .invoke("guest-failing", js.Array[String](), input, noStdin, noStdout, noStderr)
                   .asInstanceOf[js.Promise[JsInvocationResult]]
               )
        custom  = err.selectDynamic("val")
        payload = SchemaWireInterop.typedFromJs(
                    custom.selectDynamic("payload").asInstanceOf[golem.host.js.schema.JsTypedSchemaValue]
                  )
      } yield assertTrue(
        err.tag.asInstanceOf[String] == "custom-error",
        custom.selectDynamic("name").asInstanceOf[String] == "failure",
        payload == typed("boom")
      )
    },
    test("provider invocation default-finishes stdout after structured success") {
      val tool        = stdoutTool("guest-stdout-success")
      val attachments = invocationAttachments()
      ToolRegistry.registerInvoker(tool, stdoutInvoker(tool, Right(ToolInvokeResult(None))))
      fromPromise(
        invokeAtGuest(
          tool.toolName,
          encodedInput(emptyInput(tool)),
          None,
          Some(attachments.stdout)
        )
      ).map { result =>
        val hasNoResult = result.result.toOption.isEmpty
        assertTrue(hasNoResult, attachments.stdoutFinishes() == 1)
      }
    },
    test("provider invocation preserves a declared error when default-finishing stdout fails") {
      val tool        = stdoutTool("guest-stdout-error")
      val attachments = invocationAttachments(cleanupFails = true)
      ToolRegistry.registerInvoker(
        tool,
        stdoutInvoker(
          tool,
          Left(
            ToolInvokeError.UnknownToolError(
              "failure",
              TypedSchemaValue(strGraph, SchemaValue.StringValue("boom"))
            )
          )
        )
      )
      for {
        error <- rejectionOf(
                   invokeAtGuest(
                     tool.toolName,
                     encodedInput(emptyInput(tool)),
                     Some(attachments.stdin),
                     Some(attachments.stdout)
                   )
                 )
      } yield assertTrue(
        error.tag.asInstanceOf[String] == "custom-error",
        attachments.stdinCloses() == 1,
        attachments.stdoutFinishes() == 1
      )
    },
    test("malformed returned success and undeclared named error finish outputs instead of crashing") {
      val outcomes = List(
        Right(ToolInvokeResult(Some(TypedSchemaValue(strGraph, SchemaValue.StringValue("unexpected"))))),
        Left(ToolInvokeError.UnknownToolError("undeclared", TypedSchemaValue(strGraph, SchemaValue.StringValue("bad"))))
      )
      ZIO
        .foreach(outcomes.zipWithIndex.flatMap { case (outcome, index) =>
          List((outcome, index, false), (outcome, index, true))
        }) { case (outcome, index, wire) =>
          val tool        = dualOutputTool(s"guest-invalid-return-$index-$wire")
          val attachments = invocationAttachments()
          val stderr      = invocationAttachments()
          if (wire)
            ToolImplementationRuntime.registerWire(
              WireToolImplementation(
                tool.tryToTool.toOption.get,
                List(
                  WireToolBinding(
                    List(Nil),
                    tool.commands.head.body.get.stdout,
                    tool.commands.head.body.get.stderr,
                    _ =>
                      Future.successful(
                        outcome.left.map(ToolInvokeError.toWire).map(_.result.map(SchemaWire.typedSchemaValueToWit))
                      )
                  )
                )
              )
            )
          else ToolRegistry.registerInvoker(tool, stdoutInvoker(tool, outcome))
          rejectionOf(
            invokeAtGuest(
              tool.toolName,
              encodedInput(emptyInput(tool)),
              None,
              Some(attachments.stdout),
              Some(stderr.stdout)
            )
          ).map { error =>
            assertTrue(
              error.tag.asInstanceOf[String] == "invalid-result",
              attachments.stdoutFinishes() == 1,
              attachments.stdoutFailures() == 0,
              attachments.stdoutDisposals() == 1,
              stderr.stdoutFinishes() == 1,
              stderr.stdoutFailures() == 0,
              stderr.stdoutDisposals() == 1
            )
          }
        }
        .map(_.reduce(_ && _))
    },
    test("wire returned invalid payload releases its owned stream exactly once") {
      val tool     = dualOutputTool("guest-wire-invalid-capability")
      val stdout   = invocationAttachments()
      val stderr   = invocationAttachments()
      var releases = 0
      val released = Promise[Unit]()
      val source   = AgentStream.fromPull[String](
        () => Future.successful(None),
        () => {
          releases += 1
          released.trySuccess(())
          Future.successful(())
        }
      )
      val value = SchemaWire.typedSchemaValueToWit(IntoSchema[AgentStream[String]].toTyped(source))
      ToolImplementationRuntime.registerWire(
        WireToolImplementation(
          tool.tryToTool.toOption.get,
          List(
            WireToolBinding(
              List(Nil),
              tool.commands.head.body.get.stdout,
              tool.commands.head.body.get.stderr,
              _ => Future.successful(Right(Some(value)))
            )
          )
        )
      )
      for {
        error <-
          rejectionOf(
            invokeAtGuest(tool.toolName, encodedInput(emptyInput(tool)), None, Some(stdout.stdout), Some(stderr.stdout))
          )
        _ <- ZIO.fromFuture(_ => released.future)
      } yield assertTrue(
        error.tag.asInstanceOf[String] == "invalid-result",
        releases == 1,
        stdout.stdoutFinishes() == 1,
        stderr.stdoutFinishes() == 1
      )
    },
    test("ordinary handler failure remains a trap and fails both outputs") {
      ZIO
        .foreach(List(false, true).flatMap(wire => List((wire, false), (wire, true)))) { case (wire, cancel) =>
          val tool             = dualOutputTool(s"guest-handler-crash-$wire-$cancel")
          val stdout           = invocationAttachments(cleanupFails = true)
          val stderr           = invocationAttachments(cleanupFails = true)
          val crash: Throwable =
            if (cancel) new java.util.concurrent.CancellationException("cancelled")
            else new IllegalStateException("handler crashed")
          if (wire)
            ToolImplementationRuntime.registerWire(
              WireToolImplementation(
                tool.tryToTool.toOption.get,
                List(
                  WireToolBinding(
                    List(Nil),
                    tool.commands.head.body.get.stdout,
                    tool.commands.head.body.get.stderr,
                    _ => Future.failed(crash)
                  )
                )
              )
            )
          else
            ToolRegistry.registerInvoker(
              tool,
              ToolImplementationRuntime.adaptHandler(
                tool,
                ToolImplementationHandle(
                  _ => Right(tool),
                  List(ToolMethodBinding(tool.toolName, Nil, _ => Future.failed(crash))),
                  Nil
                )
              )
            )
          fromPromise(
            invokeAtGuest(tool.toolName, encodedInput(emptyInput(tool)), None, Some(stdout.stdout), Some(stderr.stdout))
          ).either.map { result =>
            assertTrue(
              result == Left(crash),
              stdout.stdoutFinishes() == 0,
              stderr.stdoutFinishes() == 0,
              stdout.stdoutFailures() == 1,
              stderr.stdoutFailures() == 1,
              stdout.stdoutDisposals() == 1,
              stderr.stdoutDisposals() == 1
            )
          }
        }
        .map(_.reduce(_ && _))
    },
    test("accepted attachments stay live through the invocation and close exactly once") {
      val tool                              = attachmentTool("guest-attachment-transfer")
      val attachments                       = invocationAttachments()
      val completed                         = Promise[Either[WitToolError, ToolInvocationResult]]()
      var acceptedIn                        = Option.empty[ToolInputStream]
      var acceptedOut                       = Option.empty[ToolOutputStream]
      val invoker: ToolRegistry.ToolInvoker = (_, _, stdin, stdout, _, _) => {
        acceptedIn = stdin
        acceptedOut = stdout
        completed.future
      }
      ToolRegistry.registerInvoker(tool, invoker)
      val invocation = fromPromise(
        invokeAtGuest(
          tool.toolName,
          encodedInput(emptyInput(tool)),
          Some(attachments.stdin),
          Some(attachments.stdout)
        )
      )
      for {
        before <- ZIO.succeed(
                    (
                      acceptedIn.nonEmpty,
                      acceptedOut.nonEmpty,
                      attachments.stdinCloses(),
                      attachments.stdoutFinishes(),
                      attachments.stdoutDisposals()
                    )
                  )
        _ <- ZIO.fromFuture(_ => acceptedIn.get.cancel())
        _ <- ZIO.fromFuture(_ => acceptedOut.get.finish())
        _ <- ZIO.succeed(completed.success(Right(ToolInvocationResult(None))))
        _ <- invocation
      } yield assertTrue(
        before == (true, true, 0, 0, 0),
        attachments.stdinCloses() == 1,
        attachments.stdoutFinishes() == 1,
        attachments.stdoutDisposals() == 1
      )
    },
    test("missing declared attachments release every supplied peer") {
      val missingStdinTool = attachmentTool("guest-missing-stdin")
      val missingStdin     = invocationAttachments()
      ToolRegistry.registerInvoker(missingStdinTool, attachmentInvoker(missingStdinTool))
      val missingStdoutTool = attachmentTool("guest-missing-stdout")
      val missingStdout     = invocationAttachments()
      ToolRegistry.registerInvoker(missingStdoutTool, attachmentInvoker(missingStdoutTool))
      for {
        stdinError <- rejectionOf(
                        invokeAtGuest(
                          missingStdinTool.toolName,
                          encodedInput(emptyInput(missingStdinTool)),
                          None,
                          Some(missingStdin.stdout)
                        )
                      )
        stdoutError <- rejectionOf(
                         invokeAtGuest(
                           missingStdoutTool.toolName,
                           encodedInput(emptyInput(missingStdoutTool)),
                           Some(missingStdout.stdin),
                           None
                         )
                       )
      } yield assertTrue(
        stdinError.tag.asInstanceOf[String] == "invalid-input",
        missingStdin.stdoutFinishes() == 1,
        stdoutError.tag.asInstanceOf[String] == "invalid-input",
        missingStdout.stdinCloses() == 1
      )
    },
    test("cleanup failures do not mask synchronous or asynchronous invocation failures") {
      val syncTool    = stdoutTool("guest-sync-failure")
      val syncFailure = new RuntimeException("synchronous failure")
      ToolRegistry.registerInvoker(syncTool, (_, _, _, _, _, _) => throw syncFailure)
      val syncAttachments = invocationAttachments(cleanupFails = true)
      val asyncTool       = stdoutTool("guest-async-failure")
      val asyncFailure    = new RuntimeException("asynchronous failure")
      ToolRegistry.registerInvoker(asyncTool, (_, _, _, _, _, _) => Future.failed(asyncFailure))
      val asyncAttachments = invocationAttachments(cleanupFails = true)
      for {
        syncError <- fromPromise(
                       invokeAtGuest(
                         syncTool.toolName,
                         encodedInput(emptyInput(syncTool)),
                         Some(syncAttachments.stdin),
                         Some(syncAttachments.stdout)
                       )
                     ).flip
        asyncError <- fromPromise(
                        invokeAtGuest(
                          asyncTool.toolName,
                          encodedInput(emptyInput(asyncTool)),
                          Some(asyncAttachments.stdin),
                          Some(asyncAttachments.stdout)
                        )
                      ).flip
      } yield assertTrue(
        syncError.getMessage.contains(syncFailure.getMessage),
        syncAttachments.stdinCloses() == 1,
        syncAttachments.stdoutFinishes() == 0,
        syncAttachments.stdoutFailures() == 1,
        asyncError.getMessage.contains(asyncFailure.getMessage),
        asyncAttachments.stdinCloses() == 1,
        asyncAttachments.stdoutFinishes() == 0,
        asyncAttachments.stdoutFailures() == 1
      )
    },
    test("malformed input releases invocation attachments before returning invalid-input") {
      val captured    = echoCaptured
      val _           = captured
      val attachments = invocationAttachments()
      for {
        err <- rejectionOf(
                 invokeAtGuest(
                   "guest-echo",
                   js.Dynamic.literal("graph" -> js.Dynamic.literal()),
                   Some(attachments.stdin),
                   Some(attachments.stdout)
                 )
               )
      } yield assertTrue(
        err.tag.asInstanceOf[String] == "invalid-input",
        attachments.stdinCloses() == 1,
        attachments.stdoutFinishes() == 0,
        attachments.stdoutDisposals() == 1
      )
    },
    test("provider structured success survives attachment cleanup failure") {
      val tool        = stdoutTool("guest-cleanup-failure-success")
      val attachments = invocationAttachments(cleanupFails = true)
      ToolRegistry.registerInvoker(tool, stdoutInvoker(tool, Right(ToolInvokeResult(None))))
      fromPromise(
        invokeAtGuest(
          tool.toolName,
          encodedInput(emptyInput(tool)),
          Some(attachments.stdin),
          Some(attachments.stdout)
        )
      ).map { result =>
        val hasNoResult = result.result.toOption.isEmpty
        assertTrue(
          hasNoResult,
          attachments.stdinCloses() == 1,
          attachments.stdoutFinishes() == 1,
          attachments.stdoutDisposals() == 1
        )
      }
    },
    test("provider terminal tuples preserve partial stdout, stderr, outcome, and cleanup independently") {
      final case class Scenario(
        name: String,
        failure: Option[ByteStreamFailure],
        outcome: Either[ToolInvokeError[TypedSchemaValue], Unit],
        expectedResult: String,
        expectedTerminal: String,
        cleanupFails: Boolean = false
      )
      val payload   = TypedSchemaValue(strGraph, SchemaValue.StringValue("bad request"))
      val scenarios = List(
        Scenario("success", None, Right(()), "success", "ended"),
        Scenario("success-finish-errors", None, Right(()), "success", "ended", cleanupFails = true),
        Scenario(
          "error-finish-errors",
          None,
          Left(ToolInvokeError.UnknownToolError("invalid-request", payload)),
          "custom-error",
          "ended",
          cleanupFails = true
        ),
        Scenario(
          "declared-error",
          None,
          Left(ToolInvokeError.UnknownToolError("invalid-request", payload)),
          "custom-error",
          "ended"
        ),
        Scenario(
          "explicit-failure-success",
          Some(ByteStreamFailure.Failed("stdout failed")),
          Right(()),
          "success",
          "failed:failed"
        ),
        Scenario(
          "explicit-cancellation-success",
          Some(ByteStreamFailure.Cancelled),
          Right(()),
          "success",
          "failed:cancelled"
        )
      )
      ZIO
        .foreach(scenarios.zipWithIndex) { case (scenario, index) =>
          val tool   = dualOutputTool(s"guest-terminal-${scenario.name}-$index")
          val stdin  = invocationAttachments()
          val stdout = invocationAttachments(cleanupFails = scenario.cleanupFails, disposeFails = scenario.cleanupFails)
          val stderr = invocationAttachments(cleanupFails = scenario.cleanupFails, disposeFails = scenario.cleanupFails)
          ToolRegistry.registerInvoker(
            tool,
            lifecycleInvoker(
              tool,
              "partial-out".getBytes("UTF-8"),
              Array[Byte](0, 1, 2),
              scenario.failure,
              scenario.outcome
            )
          )
          fromPromise(
            invokeAtGuest(
              tool.toolName,
              encodedInput(emptyInput(tool)),
              Some(stdin.stdin),
              Some(stdout.stdout),
              Some(stderr.stdout)
            )
          ).either.map { result =>
            val resultTag = result match {
              case Right(_)                          => "success"
              case Left(js.JavaScriptException(raw)) => raw.asInstanceOf[js.Dynamic].tag.asInstanceOf[String]
              case Left(other)                       => other.getClass.getSimpleName
            }
            assertTrue(
              resultTag == scenario.expectedResult,
              stdout.stdoutBytes() == "partial-out".getBytes("UTF-8").toList,
              stdout.stdoutTerminal().contains(scenario.expectedTerminal),
              stderr.stdoutBytes() == List[Byte](0, 1, 2),
              stderr.stdoutTerminal().contains("ended"),
              stdin.stdinCloses() == 1,
              stdout.stdoutDisposals() == 1,
              stderr.stdoutDisposals() == 1
            )
          }
        }
        .map(_.reduce(_ && _))
    },
    test("invoke_rejects_malformed_input_with_invalid_input") {
      val captured = echoCaptured
      val _        = captured
      for {
        err <- rejectionOf(
                 guest
                   .invoke(
                     "guest-echo",
                     js.Array[String](),
                     js.Dynamic.literal("graph" -> js.Dynamic.literal()),
                     js.undefined,
                     js.undefined,
                     js.undefined
                   )
                   .asInstanceOf[js.Promise[JsInvocationResult]]
               )
      } yield assertTrue(err.tag.asInstanceOf[String] == "invalid-input")
    }
  ) @@ TestAspect.sequential
}

/** Test-side helper to read the root command name off a JS tool facade. */
private object ToolWireInteropAccess {
  def rootName(tool: JsTool): String =
    tool.commands.nodes(0).name
}
