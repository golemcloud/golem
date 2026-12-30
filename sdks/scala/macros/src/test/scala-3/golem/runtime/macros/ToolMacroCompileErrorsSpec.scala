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

package golem.runtime.macros

import zio.test.*

import scala.compiletime.testing.typeCheckErrors

/**
 * Verifies the compile-time authoring errors of the tool macros, mirroring the
 * Rust SDK's UI-fail cases plus the attribute-grammar validations.
 */
object ToolMacroCompileErrorsSpec extends ZIOSpecDefault {

  private inline def errorsOf(inline code: String): List[String] =
    typeCheckErrors(code).map(_.message)

  private inline val prelude =
    """
    import golem.runtime.annotations.*
    import golem.runtime.macros.ToolDefinitionMacro
    """

  /**
   * The start of the shared message that refuses a principal or a caller in a
   * tool signature.
   */
  private val liveValueRefusal = "Principal and Caller cannot appear in a method, constructor or tool signature"

  override def spec: Spec[TestEnvironment, Any] =
    suite("ToolMacroCompileErrorsSpec")(
      test("resource annotations reject empty payloads and missing output references") {
        val empty = errorsOf(prelude + """
          @toolDefinition trait Empty {
            @resource(payload = "") def run(): String
          }
          ToolDefinitionMacro.metadata[Empty]
          """)
        val missing = errorsOf(prelude + """
          @toolDefinition trait Missing {
            @resource(payload = "stdout") def run(): String
          }
          ToolDefinitionMacro.metadata[Missing]
          class Impl extends Missing { def run(): String = "report" }
          golem.runtime.macros.WireToolMacro.handle[Missing, Impl]
          """)
        assertTrue(
          empty.exists(_.contains("@resource payload must not be empty")),
          missing.exists(_.contains("unknown output stream: stdout"))
        )
      },
      test("grouping methods cannot carry resource declarations") {
        val errors = errorsOf(prelude + """
          @toolDefinition trait Child { def run(): Unit }
          @toolDefinition trait Parent {
            @resource(payload = "stdout") def child(): Child
          }
          ToolDefinitionMacro.metadata[Parent]
          """)
        assertTrue(errors.exists(_.contains("@resource is only allowed on callable command bodies")))
      },
      test("grouping methods cannot carry prompt hints") {
        val errors = errorsOf(prelude + """
          @toolDefinition trait Child { def run(): Unit }
          @toolDefinition trait Parent {
            @prompt("") def child(): Child
          }
          ToolDefinitionMacro.metadata[Parent]
          """)
        assertTrue(errors.exists(_.contains("@prompt is only allowed on callable command bodies")))
      },
      test("env metadata is rejected on fixed and tail positionals") {
        val fixed = errorsOf(prelude + """
          @toolDefinition trait Fixed {
            @arg("value", env = "VALUE") def run(value: String): Unit
          }
          ToolDefinitionMacro.metadata[Fixed]
          """)
        val tail = errorsOf(prelude + """
          @toolDefinition trait Tail {
            @arg("values", scope = "tail", env = "VALUES") def run(values: Seq[String]): Unit
          }
          ToolDefinitionMacro.metadata[Tail]
          """)
        assertTrue(
          fixed.exists(_.contains("`env` is not valid on a positional")),
          tail.exists(_.contains("`env` is not valid on a tail positional"))
        )
      },
      test("@arg referring to an unknown parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Grep {
            @arg("missing", scope = "option")
            def grep(pattern: String): Unit
          }
          ToolDefinitionMacro.metadata[Grep]
          """
        )
        assertTrue(
          errors.exists(
            _.contains("@arg(...) refers to unknown parameter `missing`; the method has no such parameter")
          )
        )
      },
      test("an invalid command cache declaration is rejected") {
        val notReadOnly = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(cache = "ttl(30 seconds)") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val idempotentOnly = errorsOf(prelude + """
          @toolDefinition trait T {
            @annotations(readOnly = false, idempotent = true, cache = "ttl(30 seconds)") def run(): Unit
          }
          ToolDefinitionMacro.metadata[T]
          """)
        val zero = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "ttl(0 seconds)") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val negative = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "ttl(-5 seconds)") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val tooLong = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "ttl(200000 days)") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val malformed = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "ttl(soon)") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val untilWrite = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "until-write") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        val noCache = errorsOf(prelude + """
          @toolDefinition trait T { @annotations(readOnly = true, cache = "no-cache") def run(): Unit }
          ToolDefinitionMacro.metadata[T]
          """)
        assertTrue(
          notReadOnly.exists(_.contains("cache needs readOnly = true")),
          idempotentOnly.exists(_.contains("cache needs readOnly = true")),
          zero.exists(_.contains("ttl duration must be positive")),
          negative.exists(_.contains("ttl duration must be positive")),
          tooLong.exists(_.contains("ttl duration is too long")),
          malformed.exists(_.contains("invalid duration in ttl")),
          untilWrite.exists(_.contains("only ttl(<duration>) is valid")),
          noCache.exists(_.contains("only ttl(<duration>) is valid"))
        )
      },
      test("implicit-body method name divergence") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Grep {
            @command(name = "search")
            def grep(pattern: String): Unit
          }
          ToolDefinitionMacro.metadata[Grep]
          """
        )
        assertTrue(
          errors.exists(
            _.contains(
              "the implicit-body method's @command(name = \"search\") diverges from the tool name " +
                "\"grep\"; the root command name must equal the tool name (§5.8.1)"
            )
          )
        )
      },
      test("@result on a subtree method") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Rem {
            def list(): Unit
          }
          @toolDefinition(version = "1.0.0")
          trait Git {
            @result(formatters = Array("json"))
            def rem(): Rem
          }
          ToolDefinitionMacro.metadata[Git]
          """
        )
        assertTrue(
          errors.exists(_.contains("@constraint / @result are not supported on a subtree method"))
        )
      },
      test("Option flag parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("verbose", kind = "flag")
            def run(verbose: Option[Boolean]): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains("a flag parameter must not be `Option[_]`")))
      },
      test("count flag parameter must be Int") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("verbose", kind = "count-flag")
            def run(verbose: String): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains("a count flag parameter must be `Int`")))
      },
      test("at most one tail positional") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("first", scope = "tail")
            @arg("second", scope = "tail")
            def run(first: Seq[String], second: Seq[String]): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains("a command may have at most one tail positional")))
      },
      test("invalid arg scope value") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("input", scope = "bogus")
            def run(input: String): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(
          errors.exists(
            _.contains("invalid arg scope `bogus`; expected one of: global, positional, option, flag, tail")
          )
        )
      },
      test("duplicate @arg for one parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("input", doc = "a")
            @arg("input", doc = "b")
            def run(input: String): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains("duplicate @arg(...) for parameter `input`")))
      },
      test("@arg on an auto-injected InvocationContext parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("context", doc = "who")
            def run(input: String, context: golem.InvocationContext): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(
          errors.exists(
            _.contains(
              "auto-injected InvocationContext parameters cannot have @arg annotations because they are " +
                "not part of the tool input schema"
            )
          )
        )
      },
      test("a live value in a tool signature is refused: a Principal parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(who: golem.Principal): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("a live value in a tool signature is refused: a Caller parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(name: String, who: golem.Caller): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("a live value in a tool signature is refused: a list of Principal parameters") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(who: List[golem.Principal]): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("a live value in a tool signature is refused: an optional Caller parameter") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(who: Option[golem.Caller]): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("a live value in a tool signature is refused: a Principal result") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(name: String): golem.Principal
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("a live value in a tool signature is refused: a Caller result") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(name: String): golem.Caller
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.exists(_.contains(liveValueRefusal)))
      },
      test("multiple implicit-body methods") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait RunIt {
            def runIt(a: String): Unit
            def run_it(b: String): Unit
          }
          ToolDefinitionMacro.metadata[RunIt]
          """
        )
        assertTrue(
          errors.exists(
            _.contains(
              "multiple methods map to the tool's root command name `run-it`; only one method may " +
                "be the implicit-body handler (§5.8.1)"
            )
          )
        )
      },
      test("command name colliding with the root name") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Tools {
            def tools(a: String): Unit
            @command(name = "tools")
            def other(b: String): Unit
          }
          ToolDefinitionMacro.metadata[Tools]
          """
        )
        assertTrue(
          errors.exists(
            _.contains(
              "command `tools` collides with the tool's root command name; rename the method or " +
                "use @command(name = ...)"
            )
          )
        )
      },
      test("global positional is rejected") {
        val errors = errorsOf(
          prelude + """
          @toolDefinition(version = "1.0.0")
          trait Run {
            @arg("input", scope = "global", kind = "flag")
            def run(input: Seq[String]): Unit
          }
          ToolDefinitionMacro.metadata[Run]
          """
        )
        assertTrue(errors.nonEmpty)
      },
      test("stateful tool implementation classes are rejected") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolImplementationMacro
          @toolDefinition(version = "1.0.0")
          trait Run {
            def run(input: String): Unit
          }
          final class RunImpl(state: String) extends Run {
            def run(input: String): Unit = ()
          }
          ToolImplementationMacro.handle[Run, RunImpl]
          """
        )
        assertTrue(
          errors.exists(_.contains("a tool implementation class must have an empty primary constructor"))
        )
      },
      test("stateful tool middleware classes are rejected") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.tool.*
          import scala.concurrent.Future
          @toolDefinition(version = "1.0.0")
          trait Run { def run(input: String): String }
          trait RunUnderlying
          trait RunMiddleware extends RunMiddleware.Adapter[RunUnderlying]
          object RunMiddleware {
            trait Adapter[U] {
              def run(underlying: U, input: String): Future[Either[ToolInvokeError[Nothing], String]]
            }
          }
          final class RunPolicy(state: String) extends RunMiddleware {
            def run(
              underlying: RunUnderlying,
              input: String
            ): Future[Either[ToolInvokeError[Nothing], String]] = Future.successful(Right(input))
          }
          ToolMiddlewareMacro.transparentHandle[Run, RunUnderlying, RunMiddleware, RunPolicy](_ => null)
          """
        )
        assertTrue(
          errors.exists(_.contains("RunPolicy must have an empty primary constructor"))
        )
      },
      test("generic tool middleware classes are rejected") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.tool.*
          import scala.concurrent.Future
          @toolDefinition(version = "1.0.0")
          trait Run { def run(input: String): String }
          trait RunUnderlying
          trait RunMiddleware extends RunMiddleware.Adapter[RunUnderlying]
          object RunMiddleware {
            trait Adapter[U] {
              def run(underlying: U, input: String): Future[Either[ToolInvokeError[Nothing], String]]
            }
          }
          final class RunPolicy[A] extends RunMiddleware {
            def run(
              underlying: RunUnderlying,
              input: String
            ): Future[Either[ToolInvokeError[Nothing], String]] = Future.successful(Right(input))
          }
          ToolMiddlewareMacro.transparentHandle[Run, RunUnderlying, RunMiddleware, RunPolicy[String]](_ => null)
          """
        )
        assertTrue(
          errors.exists(_.contains("tool middleware implementation must not have type parameters"))
        )
      },
      test("middleware registration rejects a prefix-matching impostor surface") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.tool.*
          import scala.concurrent.Future
          @toolDefinition(version = "1.0.0")
          trait Run { def run(input: String): String }
          trait RunUnderlying
          trait RunMiddleware extends RunMiddleware.Adapter[RunUnderlying]
          object RunMiddleware {
            trait Adapter[U] {
              def run(underlying: U, input: String): Future[Either[ToolInvokeError[Nothing], String]]
            }
          }
          trait RunMiddlewareFake {
            def run(
              underlying: RunUnderlying,
              input: String
            ): Future[Either[ToolInvokeError[Nothing], String]]
          }
          final class RunPolicy extends RunMiddlewareFake {
            def run(
              underlying: RunUnderlying,
              input: String
            ): Future[Either[ToolInvokeError[Nothing], String]] = Future.successful(Right(input))
          }
          ToolMiddlewareMacro.transparentHandle[Run, RunUnderlying, RunMiddlewareFake, RunPolicy](_ => null)
          """
        )
        assertTrue(errors.exists(_.contains("expected generated middleware surface")))
      },
      test("adapter middleware expected type must match its generated underlying") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.tool.*
          import scala.concurrent.Future
          @toolDefinition(version = "1.0.0")
          trait Run { def run(input: String): String }
          @toolDefinition(version = "1.0.0")
          trait Backend { def execute(input: String): String }
          trait BackendUnderlying
          object RunMiddleware {
            trait Adapter[U] {
              def run(underlying: U, input: String): Future[Either[ToolInvokeError[Nothing], String]]
            }
          }
          final class RunPolicy extends RunMiddleware.Adapter[BackendUnderlying] {
            def run(
              underlying: BackendUnderlying,
              input: String
            ): Future[Either[ToolInvokeError[Nothing], String]] = Future.successful(Right(input))
          }
          ToolMiddlewareMacro.adapterHandle[
            Run,
            Run,
            BackendUnderlying,
            RunMiddleware.Adapter[BackendUnderlying],
            RunPolicy
          ](_ => null)
          """
        )
        assertTrue(
          errors.exists(message =>
            message.contains("expected generated underlying type") && message.contains("RunUnderlying")
          )
        )
      },
      test("stateful universal tool middleware classes are rejected") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.schema.TypedSchemaValue
          import golem.tool.*
          import scala.concurrent.Future
          @universalToolMiddleware(name = "universal")
          final class UniversalPolicy(state: String) extends UniversalToolMiddleware {
            def invoke(
              invocation: UniversalToolMiddlewareInvocation[ToolMiddleware.NoParameters],
              underlying: UniversalToolUnderlying
            ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolMiddlewareResult]] =
              underlying.invoke(invocation.commandPath, invocation.input, invocation.stdin)
          }
          ToolMiddlewareMacro.universalHandle[UniversalPolicy]
          """
        )
        assertTrue(
          errors.exists(_.contains("UniversalPolicy must have an empty primary constructor"))
        )
      },
      test("universal tool middleware classes must directly extend the universal surface") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.schema.TypedSchemaValue
          import golem.tool.*
          import scala.concurrent.Future
          abstract class StatefulUniversalPolicy(val state: String) extends UniversalToolMiddleware {
            def invoke(
              invocation: UniversalToolMiddlewareInvocation[ToolMiddleware.NoParameters],
              underlying: UniversalToolUnderlying
            ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolMiddlewareResult]] =
              underlying.invoke(invocation.commandPath, invocation.input, invocation.stdin)
          }
          @universalToolMiddleware(name = "universal")
          final class UniversalPolicy extends StatefulUniversalPolicy("state")
          ToolMiddlewareMacro.universalHandle[UniversalPolicy]
          """
        )
        assertTrue(
          errors.exists(_.contains("UniversalPolicy must directly extend golem.tool.UniversalToolMiddleware"))
        )
      },
      test("generic universal tool middleware classes are rejected") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.schema.TypedSchemaValue
          import golem.tool.*
          import scala.concurrent.Future
          @universalToolMiddleware(name = "universal")
          final class UniversalPolicy[A] extends UniversalToolMiddleware {
            def invoke(
              invocation: UniversalToolMiddlewareInvocation[ToolMiddleware.NoParameters],
              underlying: UniversalToolUnderlying
            ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolMiddlewareResult]] =
              underlying.invoke(invocation.commandPath, invocation.input, invocation.stdin)
          }
          ToolMiddlewareMacro.universalHandle[UniversalPolicy[String]]
          """
        )
        assertTrue(
          errors.exists(_.contains("tool middleware implementation must not have type parameters"))
        )
      },
      test("middleware stream handles do not expose byte operations") {
        val inputErrors = errorsOf(
          """
          import golem.tool.ToolMiddlewareInputHandle
          def read(input: ToolMiddlewareInputHandle) = input.read()
          """
        )
        val outputErrors = errorsOf(
          """
          import golem.tool.ToolMiddlewareOutputHandle
          def write(output: ToolMiddlewareOutputHandle) = output.write(Array.emptyByteArray)
          """
        )
        assertTrue(
          inputErrors.exists(_.contains("read is not a member")),
          outputErrors.exists(_.contains("write is not a member"))
        )
      },
      test("universal tool middleware classes require their annotation") {
        val errors = errorsOf(
          prelude + """
          import golem.runtime.macros.ToolMiddlewareMacro
          import golem.schema.TypedSchemaValue
          import golem.tool.*
          import scala.concurrent.Future
          final class UniversalPolicy extends UniversalToolMiddleware {
            def invoke(
              invocation: UniversalToolMiddlewareInvocation[ToolMiddleware.NoParameters],
              underlying: UniversalToolUnderlying
            ): Future[Either[ToolInvokeError[TypedSchemaValue], ToolMiddlewareResult]] =
              underlying.invoke(invocation.commandPath, invocation.input, invocation.stdin)
          }
          ToolMiddlewareMacro.universalHandle[UniversalPolicy]
          """
        )
        assertTrue(
          errors.exists(_.contains("must have exactly one @universalToolMiddleware annotation"))
        )
      }
    )
}
