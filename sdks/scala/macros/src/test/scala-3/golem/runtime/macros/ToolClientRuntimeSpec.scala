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

import golem.runtime.annotations.*
import golem.schema.{FromSchema, IntoSchema, SchemaValue, TypedSchemaValue}
import golem.schema.validation.ValueValidation
import golem.tool.*
import zio.ZIO
import zio.test.*

import scala.concurrent.Future

/**
 * Verifies the typed-client call path exactly as the tool RPC codegen emits it
 * (see `ToolRpcCodegen`): the descriptor lookup through
 * [[ToolDefinitionMacro.tryMetadata]], canonical input assembly (static model
 * and inherited-prefix dynamic paths), command path construction, subtree
 * prefix packing, and typed error decoding — all against a fake transport.
 */
object ToolClientRuntimeSpec extends ZIOSpecDefault {

  enum GitError {
    @error(kind = "usage", exitCode = 2)
    case Bad(message: String)
  }

  @toolDefinition(version = "1.0.0")
  trait Git {
    @arg("git-dir", scope = "global")
    def git(gitDir: String): Unit

    def status(short: Boolean): Either[GitError, String]

    @arg("maybe", scope = "positional", required = false)
    def choose(maybe: Option[String]): String

    @arg("verbose", kind = "flag")
    def remote(verbose: Boolean): Remote
  }

  @toolDefinition(version = "1.0.0")
  trait Remote {
    def add(name: String, url: String): String
  }

  private final class RecordingTransport(
    response: Either[ToolRpcFailure, Option[SchemaValue]]
  ) extends ToolRpcTransport {
    var lastCommandPath: List[String]       = Nil
    var lastInput: Option[TypedSchemaValue] = None
    var lastStdin: Option[ToolInputStream]  = None

    def start(
      commandPath: List[String],
      input: TypedSchemaValue,
      stdin: Option[ToolInputStream],
      stdout: Boolean,
      stderr: Boolean
    ): Either[ToolRpcFailure, ToolRpcStarted] = {
      lastCommandPath = commandPath
      lastInput = Some(input)
      lastStdin = stdin
      Right(ToolRpcStarted(None, None, Future.successful(response), () => ()))
    }
  }

  // Mirrors the generated companion caches.
  private lazy val gitDescriptor    = ToolDefinitionMacro.tryMetadata[Git]
  private lazy val remoteDescriptor = ToolDefinitionMacro.tryMetadata[Remote]
  private lazy val statusModel      = ToolClientRuntime.staticInputModel(gitDescriptor, List("status"))
  private lazy val chooseModel      = ToolClientRuntime.staticInputModel(gitDescriptor, List("choose"))
  private lazy val remoteModel      = ToolClientRuntime.prefixInputModel(gitDescriptor, List("remote"))
  private lazy val gitErrorSchema   = ToolErrorSchemaDerivation.derive[GitError]

  private def ok(text: String): Either[ToolRpcFailure, Option[SchemaValue]] =
    Right(Some(SchemaValue.StringValue(text)))

  override def spec: Spec[TestEnvironment, Any] =
    suite("ToolClientRuntimeSpec")(
      test("wire custom errors decode the named case payload, not an enum carrier") {
        import golem.schema.wire.*
        val decode  = ToolErrorSchemaDerivation.wireDecoder[GitError]
        val payload = WitTypedSchemaValue(
          WitSchemaGraph(Vector.empty, Vector.empty, 99),
          WitSchemaValueTree(Vector(WitSchemaValueNode.StringValue("selected-case")), 0)
        )
        assertTrue(
          decode(WireCustomToolError("bad", payload)) == Right(GitError.Bad("selected-case")),
          decode(WireCustomToolError("unknown", payload)).isLeft,
          decode(
            WireCustomToolError(
              "bad",
              payload.copy(value = WitSchemaValueTree(Vector(WitSchemaValueNode.S32Value(19)), 0))
            )
          ).isLeft
        )
      },
      test("compiled input graph matches canonical inherited field order") {
        import golem.schema.wire.*
        val graph = WireToolMacro.inputGraph[Git](List("status"))
        val model = gitDescriptor.flatMap(_.canonicalInputRecordSchema(1)).toOption.get
        assertTrue(graph == SchemaWire.schemaGraphToWit(model))
      },
      test("root subcommand call assembles the canonical input from the static model") {
        val transport = new RecordingTransport(ok("clean"))
        // Values deliberately listed in non-canonical order to exercise the
        // name-matching fallback (canonical order is [git-dir, short]).
        val params = ToolClientRuntime.encodeParams(
          List(
            ("short", IntoSchema[Boolean].toValue(true)),
            ("git-dir", IntoSchema[String].toValue("/repo"))
          )
        )
        val input = params.flatMap(values => ToolClientRuntime.buildInputFromModel(statusModel, values))
        ZIO
          .fromFuture(_ =>
            ToolClientRuntime.complete(
              ToolClientRuntime
                .run[GitError](transport, List("status"), input, None, gitErrorSchema.fromErrorValue(_))
            )(ToolClientRuntime.decodeValueResult(_, implicitly[FromSchema[String]]))
          )
          .map { result =>
            val record = transport.lastInput.map(_.value)
            assertTrue(
              result == Right("clean"),
              transport.lastCommandPath == List("status"),
              record == Some(
                SchemaValue.RecordValue(
                  List(SchemaValue.OptionValue(Some(SchemaValue.StringValue("/repo"))), SchemaValue.BoolValue(true))
                )
              )
            )
          }
      },
      test("optional authored values keep one carrier when omitted or supplied") {
        def pack(maybe: Option[String]) =
          ToolClientRuntime.buildInputFromModel(
            chooseModel,
            List(
              "git-dir" -> IntoSchema[String].toValue("/repo"),
              "maybe"   -> IntoSchema[Option[String]].toValue(maybe)
            )
          )
        val omitted  = pack(None)
        val supplied = pack(Some("selected"))
        assertTrue(
          omitted.map(_.value) == Right(
            SchemaValue.RecordValue(
              List(SchemaValue.OptionValue(Some(SchemaValue.StringValue("/repo"))), SchemaValue.OptionValue(None))
            )
          ),
          supplied.map(_.value) == Right(
            SchemaValue.RecordValue(
              List(
                SchemaValue.OptionValue(Some(SchemaValue.StringValue("/repo"))),
                SchemaValue.OptionValue(Some(SchemaValue.StringValue("selected")))
              )
            )
          ),
          omitted.exists(input => ValueValidation.validateValue(input.graph, input.graph.root, input.value).isRight),
          supplied.exists(input => ValueValidation.validateValue(input.graph, input.graph.root, input.value).isRight)
        )
      },
      test("subtree navigation packs the inherited prefix and calls through the child descriptor") {
        val transport = new RecordingTransport(ok("added"))
        // Mirrors the generated `remote(...)` navigation: inherited global
        // first, then the subtree method's own flag parameter.
        val prefix = List(
          ToolClientRuntime.prefixValue("git-dir", Nil, "/repo", IntoSchema[String], remoteModel),
          ToolClientRuntime.prefixValue("verbose", Nil, true, IntoSchema[Boolean], remoteModel)
        )
        // Mirrors the generated wrapper leaf `add(...)`: dynamic input against
        // the child's descriptor because a prefix is inherited.
        val params = ToolClientRuntime.encodeParams(
          List(
            ("name", IntoSchema[String].toValue("origin")),
            ("url", IntoSchema[String].toValue("https://example.com"))
          )
        )
        val input =
          params.flatMap(values => ToolClientRuntime.buildDynamicInput(remoteDescriptor, List("add"), prefix, values))
        ZIO
          .fromFuture(_ =>
            ToolClientRuntime.complete(
              ToolClientRuntime.runInfallible(transport, List("remote", "add"), input, None)
            )(ToolClientRuntime.decodeValueResult(_, implicitly[FromSchema[String]]))
          )
          .map { result =>
            val record = transport.lastInput.map(_.value)
            assertTrue(
              result == Right("added"),
              transport.lastCommandPath == List("remote", "add"),
              record == Some(
                SchemaValue.RecordValue(
                  List(
                    SchemaValue.OptionValue(Some(SchemaValue.StringValue("/repo"))),
                    SchemaValue.BoolValue(true),
                    SchemaValue.StringValue("origin"),
                    SchemaValue.StringValue("https://example.com")
                  )
                )
              )
            )
          }
      },
      test("a missing, unexpected or undecodable result is a protocol error") {
        def isProtocolError(result: Either[ToolError[Nothing], Any]) =
          result.left.toOption.exists { case ToolError.Rpc(RpcError.Protocol(_)) => true; case _ => false }
        assertTrue(
          isProtocolError(ToolClientRuntime.decodeValueResult(None, implicitly[FromSchema[String]])),
          isProtocolError(
            ToolClientRuntime.decodeValueResult(Some(SchemaValue.S32Value(1)), implicitly[FromSchema[String]])
          ),
          isProtocolError(ToolClientRuntime.decodeUnitResult(Some(SchemaValue.StringValue("extra")))),
          ToolClientRuntime.decodeUnitResult(None) == Right(())
        )
      },
      test("remote custom errors decode into the declared error type") {
        val payload   = gitErrorSchema.toErrorValue(GitError.Bad("nope")).toOption.get
        val transport = new RecordingTransport(
          Left(ToolRpcFailure.RemoteToolError(ToolInvokeError.UnknownToolError(payload.name, payload.payload)))
        )
        val params = ToolClientRuntime.encodeParams(
          List(
            ("git-dir", IntoSchema[String].toValue("/repo")),
            ("short", IntoSchema[Boolean].toValue(false))
          )
        )
        val input = params.flatMap(values => ToolClientRuntime.buildInputFromModel(statusModel, values))
        ZIO
          .fromFuture(_ =>
            ToolClientRuntime
              .run[GitError](transport, List("status"), input, None, gitErrorSchema.fromErrorValue(_))
          )
          .map(result => assertTrue(result == Left(ToolError.Tool(GitError.Bad("nope")))))
      },
      test("a missing canonical field surfaces as a protocol error") {
        val transport = new RecordingTransport(ok("unused"))
        val params    = ToolClientRuntime.encodeParams(
          List(("short", IntoSchema[Boolean].toValue(true)))
        )
        val input = params.flatMap(values => ToolClientRuntime.buildInputFromModel(statusModel, values))
        assertTrue(
          input == Left(
            ToolError.Rpc(RpcError.Protocol("missing canonical tool input field `git-dir`"))
          )
        )
      }
    )
}
