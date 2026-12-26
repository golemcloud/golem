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

package golem.runtime

import golem.{BaseAgent, FutureInterop, PrincipalRef, Snapshotted}
import golem.config.{AgentConfig, Config, ConfigHolder}
import golem.host.js.{JsSnapshot, JsSnapshottingEnabled}
import golem.runtime.annotations.{DurabilityMode, agentDefinition, agentImplementation}
import golem.runtime.autowire.{AgentDefinition, AgentImplementation, SchemaPayload}
import golem.runtime.guest.Guest
import golem.schema.{FromSchema, IntoSchema}
import zio._
import zio.test._
import zio.blocks.schema.Schema

import scala.concurrent.Future
import scala.scalajs.js
import scala.scalajs.js.typedarray.Uint8Array

object SnapshottingSpec extends ZIOSpecDefault {
  private val testAgentId = golem.AgentId(java.util.UUID.fromString("0a1b2c3d-4e5f-8a6b-9c7d-0e1f2a3b4c5d"))

  final case class RestoreConfig(endpoint: String)
  object RestoreConfig {
    implicit val schema: Schema[RestoreConfig] = Schema.derived
  }

  // ---------------------------------------------------------------------------
  // 1. Custom saveSnapshot / loadSnapshot
  // ---------------------------------------------------------------------------

  @agentDefinition("custom-snapshot-agent", snapshotting = "enabled")
  trait CustomSnapshotAgent extends BaseAgent {
    class Id(val name: String)
    def setValue(v: Int): Future[Unit]
    def getValue(): Future[Int]
  }

  @agentImplementation()
  final class CustomSnapshotAgentImpl(name: String) extends CustomSnapshotAgent {
    if (name == "fresh") CustomSnapshotAgentImpl.normalInitializationCount += 1

    private var value: Int                                       = 0
    private[runtime] var restoredContext: SnapshotRestoreContext = null

    def saveSnapshot(): Future[Array[Byte]] = Future.successful {
      Array(
        ((value >>> 24) & 0xff).toByte,
        ((value >>> 16) & 0xff).toByte,
        ((value >>> 8) & 0xff).toByte,
        (value & 0xff).toByte
      )
    }

    private[runtime] def restoreValue(restored: Int): Unit = value = restored

    override def setValue(v: Int): Future[Unit] = Future.successful { value = v }
    override def getValue(): Future[Int]        = Future.successful(value)
  }

  object CustomSnapshotAgentImpl {
    var normalInitializationCount: Int = 0

    def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[CustomSnapshotAgentImpl] =
      Future.successful {
        val value = ((bytes(0) & 0xff) << 24) |
          ((bytes(1) & 0xff) << 16) |
          ((bytes(2) & 0xff) << 8) |
          (bytes(3) & 0xff)
        val instance = new CustomSnapshotAgentImpl(s"restored:${context.identity[String](0)}")
        instance.restoredContext = context
        instance.restoreValue(value)
        instance
      }
  }

  private lazy val customDefn: AgentDefinition[CustomSnapshotAgent] =
    AgentImplementation.registerClass[CustomSnapshotAgent, CustomSnapshotAgentImpl]

  @agentDefinition("pair-snapshot-agent", snapshotting = "enabled")
  trait PairSnapshotAgent extends BaseAgent {
    class Id(val label: String, val count: Int)
  }

  @agentImplementation()
  final class PairSnapshotAgentImpl(label: String, count: Int) extends PairSnapshotAgent {
    def saveSnapshot(): Future[Array[Byte]] = Future.successful(Array.emptyByteArray)
  }

  object PairSnapshotAgentImpl {
    var restoredContext: Option[SnapshotRestoreContext] = None

    def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[PairSnapshotAgentImpl] =
      Future.successful {
        restoredContext = Some(context)
        new PairSnapshotAgentImpl(context.identity[String](0), context.identity[Int](1))
      }
  }

  private lazy val pairDefn: AgentDefinition[PairSnapshotAgent] =
    AgentImplementation.registerClass[PairSnapshotAgent, PairSnapshotAgentImpl]

  @agentDefinition("config-snapshot-agent", snapshotting = "enabled")
  trait ConfigSnapshotAgent extends BaseAgent with AgentConfig[RestoreConfig] {
    class Id()
  }

  @agentImplementation()
  final class ConfigSnapshotAgentImpl() extends ConfigSnapshotAgent {
    def saveSnapshot(): Future[Array[Byte]] = Future.successful(Array.emptyByteArray)
  }

  object ConfigSnapshotAgentImpl {
    var restoredConfig: Option[Config[RestoreConfig]] = None

    def loadSnapshot(
      bytes: Array[Byte],
      context: SnapshotRestoreContext
    ): Future[ConfigSnapshotAgentImpl] = {
      restoredConfig = Some(context.config[RestoreConfig])
      if (bytes.nonEmpty) Future.failed(new IllegalArgumentException("expected an empty snapshot"))
      else Future.successful(new ConfigSnapshotAgentImpl())
    }
  }

  private lazy val configDefn: AgentDefinition[ConfigSnapshotAgent] =
    AgentImplementation.registerClass[ConfigSnapshotAgent, ConfigSnapshotAgentImpl]

  // ---------------------------------------------------------------------------
  // 2. Snapshotted[S] mixin
  // ---------------------------------------------------------------------------

  final case class TestState(counter: Int, label: String)
  object TestState {
    implicit val schema: Schema[TestState] = Schema.derived
  }

  @agentDefinition("auto-snapshot-agent", snapshotting = "enabled")
  trait AutoSnapshotAgent extends BaseAgent {
    class Id()
    def increment(): Future[Int]
  }

  @agentImplementation()
  final class AutoSnapshotAgentImpl() extends AutoSnapshotAgent with Snapshotted[TestState] {
    var state: TestState = TestState(0, "initial")

    override def increment(): Future[Int] = Future.successful {
      state = state.copy(counter = state.counter + 1)
      state.counter
    }
  }

  object AutoSnapshotAgentImpl {
    def loadSnapshot(state: TestState, context: SnapshotRestoreContext): Future[AutoSnapshotAgentImpl] =
      Future.successful {
        val instance = new AutoSnapshotAgentImpl()
        instance.state = state
        instance
      }
  }

  private val restoreContext =
    SnapshotRestoreContext(Vector("identity"), testAgentId, None)

  private lazy val autoDefn: AgentDefinition[AutoSnapshotAgent] =
    AgentImplementation.registerClass[AutoSnapshotAgent, AutoSnapshotAgentImpl]

  private def paramCodec[A](name: String)(implicit into: IntoSchema[A], from: FromSchema[A]): ParamCodec =
    ParamCodec(name, into.asInstanceOf[IntoSchema[Any]], from.asInstanceOf[FromSchema[Any]])

  private def toUint8Array(bytes: Array[Byte]): Uint8Array = {
    val result = new Uint8Array(bytes.length)
    bytes.indices.foreach(index => result(index) = bytes(index))
    result
  }

  private def fromUint8Array(bytes: Uint8Array): Array[Byte] =
    Array.tabulate(bytes.length)(index => bytes(index).toByte)

  /** A 2.0 binary envelope: the version byte 3, then the state. */
  private def binaryEnvelope(state: Array[Byte]): Array[Byte] = 3.toByte +: state

  /** A 2.0 JSON envelope. */
  private def jsonEnvelope(state: String): Array[Byte] =
    s"""{"version":2,"state":$state}""".getBytes("UTF-8")

  private def installTestHost(typeName: String): Unit = {
    val globalThis = js.Dynamic.global.selectDynamic("globalThis")
    globalThis.updateDynamic("__golemScalaTestHost")(
      js.Dynamic.literal(
        "getEnvironment" -> (() =>
          js.Array(
            js.Array("GOLEM_AGENT_ID", testAgentId.toString),
            js.Array("GOLEM_AGENT_TYPE", typeName)
          )
        )
      )
    )
  }

  final case class CreatorState(creator: PrincipalRef, approvers: List[PrincipalRef])
  object CreatorState {
    implicit val schema: Schema[CreatorState] = Schema.derived
  }

  @agentDefinition("creator-snapshot-agent", snapshotting = "enabled")
  trait CreatorSnapshotAgent extends BaseAgent {
    class Id()
    def creator(): Future[PrincipalRef]
  }

  @agentImplementation()
  final class CreatorSnapshotAgentImpl() extends CreatorSnapshotAgent with Snapshotted[CreatorState] {
    var state: CreatorState = CreatorState(
      PrincipalRef("https://login.example/", "Subject-1"),
      List(PrincipalRef("https://other.example/", "Subject-2"))
    )
    override def creator(): Future[PrincipalRef] = Future.successful(state.creator)
  }

  object CreatorSnapshotAgentImpl {
    def loadSnapshot(state: CreatorState, context: SnapshotRestoreContext): Future[CreatorSnapshotAgentImpl] =
      Future.successful {
        val instance = new CreatorSnapshotAgentImpl()
        instance.state = state
        instance
      }
  }

  private lazy val creatorDefn: AgentDefinition[CreatorSnapshotAgent] =
    AgentImplementation.registerClass[CreatorSnapshotAgent, CreatorSnapshotAgentImpl]

  // ---------------------------------------------------------------------------
  // 3. Agent without snapshotting (disabled)
  // ---------------------------------------------------------------------------

  @agentDefinition("no-snapshot-agent")
  trait NoSnapshotAgent extends BaseAgent {
    class Id()
    def ping(): Future[String]
  }

  @agentImplementation()
  final class NoSnapshotAgentImpl() extends NoSnapshotAgent {
    override def ping(): Future[String] = Future.successful("pong")
  }

  private lazy val noSnapDefn: AgentDefinition[NoSnapshotAgent] =
    AgentImplementation.registerClass[NoSnapshotAgent, NoSnapshotAgentImpl]

  // ---------------------------------------------------------------------------
  // 4. Declared snapshot kinds
  // ---------------------------------------------------------------------------

  // No snapshot hooks: runtime image snapshots call none.
  @agentDefinition(
    "runtime-image-snapshot-agent",
    snapshotting = "periodic(2 seconds)",
    snapshotKind = SnapshotKind.runtimeImage
  )
  trait RuntimeImageSnapshotAgent extends BaseAgent {
    class Id()
    def ping(): Future[String]
  }

  @agentImplementation()
  final class RuntimeImageSnapshotAgentImpl() extends RuntimeImageSnapshotAgent {
    override def ping(): Future[String] = Future.successful("pong")
  }

  private lazy val runtimeImageDefn: AgentDefinition[RuntimeImageSnapshotAgent] =
    AgentImplementation.registerClass[RuntimeImageSnapshotAgent, RuntimeImageSnapshotAgentImpl]

  @agentDefinition("application-snapshot-agent", snapshotting = "every(3)", snapshotKind = "application")
  trait ApplicationSnapshotAgent extends BaseAgent {
    class Id()
  }

  @agentImplementation()
  final class ApplicationSnapshotAgentImpl() extends ApplicationSnapshotAgent {
    def saveSnapshot(): Future[Array[Byte]] = Future.successful(Array.emptyByteArray)
  }

  object ApplicationSnapshotAgentImpl {
    def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[ApplicationSnapshotAgentImpl] =
      Future.successful(new ApplicationSnapshotAgentImpl())
  }

  private lazy val applicationDefn: AgentDefinition[ApplicationSnapshotAgent] =
    AgentImplementation.registerClass[ApplicationSnapshotAgent, ApplicationSnapshotAgentImpl]

  // Runtime image periodic snapshots with byte hooks for manual snapshot-based updates.
  @agentDefinition("image-hooks-snapshot-agent", snapshotting = "every(2)", snapshotKind = SnapshotKind.runtimeImage)
  trait ImageHooksSnapshotAgent extends BaseAgent {
    class Id()
    def getValue(): Future[Int]
  }

  @agentImplementation()
  final class ImageHooksSnapshotAgentImpl() extends ImageHooksSnapshotAgent {
    private[runtime] var value: Int         = 0
    def saveSnapshot(): Future[Array[Byte]] = Future.successful(Array(value.toByte))
    override def getValue(): Future[Int]    = Future.successful(value)
  }

  object ImageHooksSnapshotAgentImpl {
    def loadSnapshot(bytes: Array[Byte], context: SnapshotRestoreContext): Future[ImageHooksSnapshotAgentImpl] =
      Future.successful {
        val instance = new ImageHooksSnapshotAgentImpl()
        instance.value = bytes(0).toInt
        instance
      }
  }

  private lazy val imageHooksDefn: AgentDefinition[ImageHooksSnapshotAgent] =
    AgentImplementation.registerClass[ImageHooksSnapshotAgent, ImageHooksSnapshotAgentImpl]

  // Runtime image periodic snapshots with Snapshotted[S] JSON for manual snapshot-based updates.
  @agentDefinition("image-snapshotted-agent", snapshotting = "every(2)", snapshotKind = SnapshotKind.runtimeImage)
  trait ImageSnapshottedAgent extends BaseAgent {
    class Id()
  }

  @agentImplementation()
  final class ImageSnapshottedAgentImpl() extends ImageSnapshottedAgent with Snapshotted[TestState] {
    var state: TestState = TestState(0, "initial")
  }

  object ImageSnapshottedAgentImpl {
    def loadSnapshot(state: TestState, context: SnapshotRestoreContext): Future[ImageSnapshottedAgentImpl] =
      Future.successful {
        val instance = new ImageSnapshottedAgentImpl()
        instance.state = state
        instance
      }
  }

  private lazy val imageSnapshottedDefn: AgentDefinition[ImageSnapshottedAgent] =
    AgentImplementation.registerClass[ImageSnapshottedAgent, ImageSnapshottedAgentImpl]

  // No snapshot hooks and no declared kind: the agent takes runtime images.
  @agentDefinition("undeclared-kind-snapshot-agent", snapshotting = "every(4)")
  trait UndeclaredKindSnapshotAgent extends BaseAgent {
    class Id()
    def ping(): Future[String]
  }

  @agentImplementation()
  final class UndeclaredKindSnapshotAgentImpl() extends UndeclaredKindSnapshotAgent {
    override def ping(): Future[String] = Future.successful("pong")
  }

  private lazy val undeclaredKindDefn: AgentDefinition[UndeclaredKindSnapshotAgent] =
    AgentImplementation.registerClass[UndeclaredKindSnapshotAgent, UndeclaredKindSnapshotAgentImpl]

  // Every argument is positional, so the trigger and the kind come from their positions.
  @agentDefinition(
    "positional-snapshot-agent",
    DurabilityMode.Durable,
    "",
    false,
    Array[String](),
    false,
    "",
    "every(5)",
    Array[(String, String)](),
    Array[(String, String)](),
    "",
    "",
    "",
    null,
    false,
    SnapshotKind.runtimeImage
  )
  trait PositionalSnapshotAgent extends BaseAgent {
    class Id()
  }

  @agentImplementation()
  final class PositionalSnapshotAgentImpl() extends PositionalSnapshotAgent

  private lazy val positionalDefn: AgentDefinition[PositionalSnapshotAgent] =
    AgentImplementation.registerClass[PositionalSnapshotAgent, PositionalSnapshotAgentImpl]

  // ---------------------------------------------------------------------------
  // Tests
  // ---------------------------------------------------------------------------

  def spec = suite("SnapshottingSpec")(
    suite("handler detection")(
      test("custom saveSnapshot/loadSnapshot generates snapshot handlers") {
        assertTrue(customDefn.snapshotHandlers.isDefined)
      },
      test("Snapshotted[S] mixin generates snapshot handlers") {
        assertTrue(autoDefn.snapshotHandlers.isDefined)
      },
      test("agent without snapshotting has no snapshot handlers") {
        assertTrue(noSnapDefn.snapshotHandlers.isEmpty)
      }
    ),
    suite("WIT metadata propagation")(
      test("enabled snapshotting agent has tag 'enabled' in agentType") {
        val snapshotting = customDefn.agentType.snapshotting
        val enabled      = snapshotting.asInstanceOf[JsSnapshottingEnabled].value
        assertTrue(
          snapshotting.tag == "enabled",
          enabled.trigger.tag == "default"
        )
      },
      test("an undeclared snapshot kind follows the snapshot hooks") {
        def kindOf(defn: AgentDefinition[?]): String =
          defn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value.kind.getOrElse("<none>")
        assertTrue(
          // Byte hooks are custom code.
          kindOf(customDefn) == "application",
          // Snapshotted[S] derives its JSON from Schema[S].
          kindOf(autoDefn) == "runtime-image",
          kindOf(undeclaredKindDefn) == "runtime-image",
          undeclaredKindDefn.snapshotHandlers.isEmpty
        )
      },
      test("disabled snapshotting agent has tag 'disabled' in agentType") {
        val tag = noSnapDefn.agentType.snapshotting.tag
        assertTrue(tag == "disabled")
      },
      test("a declared snapshot kind reaches the agentType") {
        val runtimeImage      = runtimeImageDefn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value
        val application       = applicationDefn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value
        val runtimeImageKind  = runtimeImage.kind.getOrElse("<none>")
        val applicationKind   = application.kind.getOrElse("<none>")
        val runtimeImageNanos = runtimeImage.trigger.asInstanceOf[js.Dynamic].selectDynamic("val").toString
        assertTrue(
          runtimeImage.trigger.tag == "periodic",
          runtimeImageNanos == "2000000000",
          runtimeImageKind == "runtime-image",
          application.trigger.tag == "every-n-invocation",
          applicationKind == "application",
          runtimeImageDefn.snapshotHandlers.isEmpty,
          applicationDefn.snapshotHandlers.isDefined
        )
      },
      test("positional snapshotting and snapshotKind arguments reach the agentType") {
        val enabled = positionalDefn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value
        val count   = enabled.trigger.asInstanceOf[js.Dynamic].selectDynamic("val").toString
        val kind    = enabled.kind.getOrElse("<none>")
        assertTrue(
          enabled.trigger.tag == "every-n-invocation",
          count == "5",
          kind == "runtime-image",
          positionalDefn.snapshotHandlers.isEmpty
        )
      },
      test("save of a runtime image agent without snapshot hooks returns an error") {
        ZIO.fromFuture { implicit ec =>
          val _     = runtimeImageDefn
          val guest = Guest.golemAgent200Guest
          val input = SchemaPayload.encode[Unit](())(InputRecordCodec.unit).asInstanceOf[js.Dynamic]
          Guest.resetForTesting()
          for {
            _ <- FutureInterop.fromPromise(
                   guest.initialize("runtime-image-snapshot-agent", input).asInstanceOf[js.Promise[Unit]]
                 )
            error <- FutureInterop.fromPromise(Guest.SaveSnapshot.save()).failed
            _      = Guest.resetForTesting()
          } yield assertTrue(error.getMessage.contains("has no snapshot hooks"))
        }
      },
      test("save of an agent without snapshot hooks and without a declared kind returns an error") {
        ZIO.fromFuture { implicit ec =>
          val _     = undeclaredKindDefn
          val guest = Guest.golemAgent200Guest
          val input = SchemaPayload.encode[Unit](())(InputRecordCodec.unit).asInstanceOf[js.Dynamic]
          Guest.resetForTesting()
          for {
            _ <- FutureInterop.fromPromise(
                   guest.initialize("undeclared-kind-snapshot-agent", input).asInstanceOf[js.Promise[Unit]]
                 )
            error <- FutureInterop.fromPromise(Guest.SaveSnapshot.save()).failed
            _      = Guest.resetForTesting()
          } yield assertTrue(error.getMessage.contains("has no snapshot hooks"))
        }
      }
    ),
    suite("custom snapshot roundtrip")(
      test("simple byte and JSON modes reject multipart data instead of dropping parts") {
        val parts = MultipartSnapshot(zio.blocks.schema.json.Json.Null, Map.empty)
        ZIO.fromFuture { implicit ec =>
          for {
            byteError <- customDefn.snapshotHandlers.get.load(parts, restoreContext).failed
            jsonError <- autoDefn.snapshotHandlers.get.load(parts, restoreContext).failed
          } yield assertTrue(byteError.isInstanceOf[SnapshotError], jsonError.isInstanceOf[SnapshotError])
        }
      },
      test("save produces application/octet-stream payload") {
        ZIO.fromFuture { implicit ec =>
          val instance = new CustomSnapshotAgentImpl("direct")
          for {
            _       <- instance.setValue(42)
            payload <- customDefn.snapshotHandlers.get.save(instance).map(_.asInstanceOf[SnapshotPayload])
          } yield assertTrue(
            payload.mimeType == "application/octet-stream",
            payload.bytes.nonEmpty
          )
        }
      },
      test("save/load roundtrip restores state") {
        ZIO.fromFuture { implicit ec =>
          val instance = new CustomSnapshotAgentImpl("direct")
          for {
            _        <- instance.setValue(42)
            payload  <- customDefn.snapshotHandlers.get.save(instance).map(_.asInstanceOf[SnapshotPayload])
            restored <- customDefn.snapshotHandlers.get.load(payload, restoreContext)
            v        <- restored.getValue()
            resaved  <- customDefn.snapshotHandlers.get.save(restored).map(_.asInstanceOf[SnapshotPayload])
          } yield assertTrue(v == 42, resaved.bytes.toSeq == payload.bytes.toSeq)
        }
      },
      test("a runtime image agent saves and loads through its byte hooks or Snapshotted[S]") {
        val hooksKind =
          imageHooksDefn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value.kind.getOrElse("<none>")
        val autoKind =
          imageSnapshottedDefn.agentType.snapshotting.asInstanceOf[JsSnapshottingEnabled].value.kind.getOrElse("<none>")
        ZIO.fromFuture { implicit ec =>
          val hooks = new ImageHooksSnapshotAgentImpl()
          hooks.value = 7
          val auto = new ImageSnapshottedAgentImpl()
          auto.state = TestState(3, "image")
          for {
            hooksPayload <- imageHooksDefn.snapshotHandlers.get.save(hooks).map(_.asInstanceOf[SnapshotPayload])
            hooksBack    <- imageHooksDefn.snapshotHandlers.get.load(hooksPayload, restoreContext)
            value        <- hooksBack.getValue()
            autoPayload  <- imageSnapshottedDefn.snapshotHandlers.get.save(auto).map(_.asInstanceOf[SnapshotPayload])
            autoBack     <- imageSnapshottedDefn.snapshotHandlers.get.load(autoPayload, restoreContext)
          } yield assertTrue(
            hooksKind == "runtime-image",
            autoKind == "runtime-image",
            value == 7,
            autoPayload.mimeType == "application/json",
            autoBack.asInstanceOf[ImageSnapshottedAgentImpl].state == TestState(3, "image")
          )
        }
      },
      test("restore receives identity and agent ID") {
        ZIO.fromFuture { implicit ec =>
          val context = SnapshotRestoreContext(
            Vector("identity"),
            testAgentId,
            None
          )
          customDefn.snapshotHandlers.get
            .load(SnapshotPayload(Array[Byte](0, 0, 0, 42), "application/octet-stream"), context)
            .map { restored =>
              val received = restored.asInstanceOf[CustomSnapshotAgentImpl].restoredContext
              assertTrue(
                received.identity[String](0) == "identity",
                received.agentId == testAgentId
              )
            }
        }
      },
      test("erased restoration decodes context without invoking the normal initialization path") {
        val identity = SchemaPayload.encode[String]("fresh")(InputRecordCodec.single[String]("name"))
        ZIO.fromFuture { implicit ec =>
          for {
            _         <- FutureInterop.fromPromise(customDefn.initialize(identity, golem.InvocationContext.anonymous))
            freshCount = CustomSnapshotAgentImpl.normalInitializationCount
            _          = CustomSnapshotAgentImpl.normalInitializationCount = 0
            restored  <- FutureInterop.fromPromise(
                          customDefn.restoreAny(
                            SnapshotPayload(Array[Byte](0, 0, 0, 42), "application/octet-stream"),
                            testAgentId,
                            identity
                          )
                        )
            restoredValue <- restored.instance.asInstanceOf[CustomSnapshotAgent].getValue()
            received       = restored.instance.asInstanceOf[CustomSnapshotAgentImpl].restoredContext
          } yield assertTrue(
            freshCount == 1,
            CustomSnapshotAgentImpl.normalInitializationCount == 0,
            restoredValue == 42,
            received.identity[String](0) == "fresh",
            received.agentId == testAgentId
          )
        }
      },
      test("erased restoration supplies fresh config and activates none when restoration fails") {
        val identity = SchemaPayload.encode[Unit](())(InputRecordCodec.unit)
        ZIO.fromFuture { implicit ec =>
          ConfigHolder.clear()
          for {
            restored <- FutureInterop.fromPromise(
                          configDefn.restoreAny(
                            SnapshotPayload(Array.emptyByteArray, "application/octet-stream"),
                            testAgentId,
                            identity
                          )
                        )
            freshConfig = ConfigSnapshotAgentImpl.restoredConfig
            failed     <- FutureInterop
                        .fromPromise(
                          configDefn.restoreAny(
                            SnapshotPayload(Array[Byte](1), "application/octet-stream"),
                            testAgentId,
                            identity
                          )
                        )
                        .failed
            configStillInactive = scala.util.Try(ConfigHolder.current[RestoreConfig]).isFailure
          } yield assertTrue(
            restored.instance.isInstanceOf[ConfigSnapshotAgentImpl],
            restored.config == freshConfig,
            failed.getMessage == "expected an empty snapshot",
            configStillInactive
          )
        }
      }
    ),
    suite("Guest restoration lifecycle")(
      test("binary restoration skips normal initialization and installs state") {
        val constructor = SchemaPayload.encode[String]("loaded-name")(InputRecordCodec.single[String]("name"))
        ZIO.fromFuture { implicit ec =>
          val _ = customDefn
          Guest.resetForTesting()
          CustomSnapshotAgentImpl.normalInitializationCount = 0
          installTestHost("custom-snapshot-agent")
          for {
            _ <- FutureInterop.fromPromise(
                   Guest.LoadSnapshot.load(
                     JsSnapshot(
                       toUint8Array(binaryEnvelope(Array[Byte](0, 0, 0, 42))),
                       "application/octet-stream"
                     ),
                     constructor
                   )
                 )
            saved  <- FutureInterop.fromPromise(Guest.SaveSnapshot.save())
            decoded =
              Guest
                .decodeSnapshotPayload(fromUint8Array(saved.payload), saved.mimeType)
                .fold(error => throw new RuntimeException(error), result => result.asInstanceOf[SnapshotPayload])
            runtimeState = Guest.stateForTesting
            _            = Guest.resetForTesting()
          } yield assertTrue(
            CustomSnapshotAgentImpl.normalInitializationCount == 0,
            runtimeState,
            decoded.bytes.toSeq == Array[Byte](0, 0, 0, 42).toSeq
          )
        }
      },
      test("JSON restoration dispatches the generated state factory through Guest") {
        val constructor = SchemaPayload.encode[Unit](())(InputRecordCodec.unit)
        ZIO.fromFuture { implicit ec =>
          val _ = autoDefn
          Guest.resetForTesting()
          installTestHost("auto-snapshot-agent")
          for {
            _ <- FutureInterop.fromPromise(
                   Guest.LoadSnapshot.load(
                     JsSnapshot(
                       toUint8Array(jsonEnvelope("""{"counter":7,"label":"loaded"}""")),
                       "application/json"
                     ),
                     constructor
                   )
                 )
            saved  <- FutureInterop.fromPromise(Guest.SaveSnapshot.save())
            decoded =
              Guest
                .decodeSnapshotPayload(fromUint8Array(saved.payload), saved.mimeType)
                .fold(error => throw new RuntimeException(error), result => result.asInstanceOf[SnapshotPayload])
            state        = new String(decoded.bytes, "UTF-8")
            runtimeState = Guest.stateForTesting
            _            = Guest.resetForTesting()
          } yield assertTrue(
            runtimeState,
            state.contains("\"counter\":7"),
            state.contains("\"label\":\"loaded\"")
          )
        }
      },
      test("failed restoration installs no runtime state and a later restoration can succeed") {
        val constructor = SchemaPayload.encode[Unit](())(InputRecordCodec.unit)
        ZIO.fromFuture { implicit ec =>
          val _ = configDefn
          Guest.resetForTesting()
          installTestHost("config-snapshot-agent")
          for {
            _ <- FutureInterop
                   .fromPromise(
                     Guest.LoadSnapshot.load(
                       JsSnapshot(
                         toUint8Array(binaryEnvelope(Array[Byte](1))),
                         "application/octet-stream"
                       ),
                       constructor
                     )
                   )
                   .failed
            failedState        = Guest.stateForTesting
            configAfterFailure = scala.util.Try(ConfigHolder.current[RestoreConfig]).isSuccess
            savedAfterFailure <- FutureInterop.fromPromise(Guest.SaveSnapshot.save())
            _                 <- FutureInterop.fromPromise(
                   Guest.LoadSnapshot.load(
                     JsSnapshot(
                       toUint8Array(binaryEnvelope(Array.emptyByteArray)),
                       "application/octet-stream"
                     ),
                     constructor
                   )
                 )
            successfulState    = Guest.stateForTesting
            configAfterSuccess = scala.util.Try(ConfigHolder.current[RestoreConfig]).isSuccess
            _                  = Guest.resetForTesting()
          } yield assertTrue(
            !failedState,
            !configAfterFailure,
            savedAfterFailure.payload.length == 0,
            successfulState,
            configAfterSuccess
          )
        }
      },
      test("restoration hands every constructor parameter of the load call to the restore factory") {
        val constructor = SchemaPayload.encode[Vector[Any]](Vector("pair-label", 37))(
          InputRecordCodec.fromParams(
            List(paramCodec[String]("label"), paramCodec[Int]("count"))
          )
        )
        ZIO.fromFuture { implicit ec =>
          val _ = pairDefn
          Guest.resetForTesting()
          PairSnapshotAgentImpl.restoredContext = None
          installTestHost("pair-snapshot-agent")
          for {
            _ <- FutureInterop.fromPromise(
                   Guest.LoadSnapshot.load(
                     JsSnapshot(
                       toUint8Array(binaryEnvelope(Array.emptyByteArray)),
                       "application/octet-stream"
                     ),
                     constructor
                   )
                 )
            received = PairSnapshotAgentImpl.restoredContext
            _        = Guest.resetForTesting()
          } yield assertTrue(
            received.map(_.identityFields) == Some(Vector("pair-label", 37)),
            received.map(_.identity[String](0)) == Some("pair-label"),
            received.map(_.identity[Int](1)) == Some(37),
            received.map(_.agentId) == Some(testAgentId)
          )
        }
      },
      test("restoration rejects a constructor tree that does not match the constructor schema") {
        val constructor = SchemaPayload.encode[String]("pair-label")(InputRecordCodec.single[String]("label"))
        ZIO.fromFuture { implicit ec =>
          val _ = pairDefn
          Guest.resetForTesting()
          PairSnapshotAgentImpl.restoredContext = None
          installTestHost("pair-snapshot-agent")
          for {
            error <- FutureInterop
                       .fromPromise(
                         Guest.LoadSnapshot.load(
                           JsSnapshot(
                             toUint8Array(binaryEnvelope(Array.emptyByteArray)),
                             "application/octet-stream"
                           ),
                           constructor
                         )
                       )
                       .failed
            runtimeState = Guest.stateForTesting
            _            = Guest.resetForTesting()
          } yield assertTrue(
            PairSnapshotAgentImpl.restoredContext.isEmpty,
            !runtimeState,
            error match {
              case js.JavaScriptException(value) =>
                value.asInstanceOf[js.Dynamic].tag.asInstanceOf[String] == "invalid-input"
              case _ => false
            }
          )
        }
      }
    ) @@ TestAspect.sequential,
    suite("Snapshotted[S] roundtrip")(
      test("save produces application/json payload with state fields") {
        ZIO.fromFuture { implicit ec =>
          val instance = new AutoSnapshotAgentImpl()
          for {
            _       <- instance.increment()
            _       <- instance.increment()
            payload <- autoDefn.snapshotHandlers.get.save(instance).map(_.asInstanceOf[SnapshotPayload])
          } yield {
            val json = new String(payload.bytes, "UTF-8")
            assertTrue(
              payload.mimeType == "application/json",
              json.contains("counter")
            )
          }
        }
      },
      test("save/load roundtrip restores a PrincipalRef held in state") {
        ZIO.fromFuture { implicit ec =>
          val instance = new CreatorSnapshotAgentImpl()
          instance.state = CreatorState(
            PrincipalRef("https://saved.example/", "Subject-3"),
            List(
              PrincipalRef("https://other.example/", "Subject-4"),
              PrincipalRef("https://third.example/", "Subject-5")
            )
          )
          for {
            payload  <- creatorDefn.snapshotHandlers.get.save(instance).map(_.asInstanceOf[SnapshotPayload])
            restored <- creatorDefn.snapshotHandlers.get.load(payload, restoreContext)
            creator  <- restored.creator()
          } yield assertTrue(
            new String(payload.bytes, "UTF-8") ==
              """{"creator":{"issuer":"https://saved.example/","subject":"Subject-3"},""" +
              """"approvers":[{"issuer":"https://other.example/","subject":"Subject-4"},""" +
              """{"issuer":"https://third.example/","subject":"Subject-5"}]}""",
            creator == PrincipalRef("https://saved.example/", "Subject-3"),
            creator != PrincipalRef("https://saved.example", "Subject-3"),
            creator != PrincipalRef("https://saved.example/", "subject-3"),
            restored.asInstanceOf[CreatorSnapshotAgentImpl].state.approvers == List(
              PrincipalRef("https://other.example/", "Subject-4"),
              PrincipalRef("https://third.example/", "Subject-5")
            )
          )
        }
      },
      test("save/load roundtrip restores state") {
        ZIO.fromFuture { implicit ec =>
          val instance = new AutoSnapshotAgentImpl()
          for {
            _        <- instance.increment()
            _        <- instance.increment()
            payload  <- autoDefn.snapshotHandlers.get.save(instance)
            restored <- autoDefn.snapshotHandlers.get.load(payload, restoreContext)
            v        <- restored.increment() // counter was 2, now should be 3
          } yield assertTrue(v == 3)
        }
      }
    )
  ) @@ TestAspect.sequential
}
