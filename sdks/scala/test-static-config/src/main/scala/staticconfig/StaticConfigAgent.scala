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

package staticconfig

import golem.BaseAgent
import golem.config.{AgentConfig, Config}
import golem.concurrent.Implicits.global
import golem.runtime.annotations.{agentDefinition, agentImplementation}
import golem.schema.WrapperMapping
import zio.blocks.schema.{Modifier, Schema}
import scala.concurrent.Future

final case class Settings(label: String, count: golem.UInt) derives Schema
final case class Node(display_name: String, next: Option[Node]) derives Schema
final case class Limit(value: Int)
object Limit {
  given mapping: WrapperMapping[Limit, Int] with {
    def wrap(value: Int): Limit = {
      require(value >= 0, "Expected a nonnegative limit")
      Limit(value)
    }
    def unwrap(value: Limit): Int = value.value
  }
  implicit lazy val schema: Schema[Limit] = Schema[Int].transform(mapping.wrap, mapping.unwrap)
}
final case class Values(
  @Modifier.config("golem.config.default", "{\"label\":\"code-default\",\"count\":31}") settings: Settings,
  @Modifier.config("golem.config.default", "[null,7,\"retained\"]") slots: (Option[Int], Option[Int], String),
  @Modifier.config("golem.config.default", "4000") max_chars: Limit,
  @Modifier.config("golem.config.default", "null") recursive: Option[Node],
  @Modifier.config("golem.config.default", "true") enabled: Boolean
) derives Schema

final case class WrappedValues(value: Values)
object WrappedValues {
  given mapping: WrapperMapping[WrappedValues, Values] with {
    def wrap(value: Values): WrappedValues   = WrappedValues(value)
    def unwrap(value: WrappedValues): Values = value.value
  }
  implicit lazy val schema: Schema[WrappedValues] = Schema[Values].transform(mapping.wrap, mapping.unwrap)
}

@agentDefinition(snapshotting = "enabled")
trait StaticConfigAgent extends BaseAgent with AgentConfig[WrappedValues] {
  class Id(val name: String)
  def read(): Future[String]
  def readPeer(): Future[String]
  def echo(value: List[Option[Limit]]): Future[List[Option[Limit]]]
}

@agentImplementation()
final class StaticConfigAgentImpl(name: String, config: Config[WrappedValues]) extends StaticConfigAgent {
  private var captured = render()

  def saveSnapshot(): Future[Array[Byte]] = Future.successful(captured.getBytes("UTF-8"))

  private def render(): String =
    s"$name|${config.value.value.settings.label}|${config.value.value.settings.count}|${config.value.value.slots}|${config.value.value.max_chars.value}|${config.value.value.recursive}|${config.value.value.enabled}"

  def read(): Future[String]                                        = Future.successful(s"$captured;${render()}")
  def echo(value: List[Option[Limit]]): Future[List[Option[Limit]]] = Future.successful(value)
  def readPeer(): Future[String]                                    =
    DirectConfigAgentClient
      .create(
        "peer",
        settings = Some(Settings("typed-peer", golem.UInt(71))),
        max_chars = Some(Limit(0)),
        enabled = Some(false)
      )
      .flatMap(_.read())
}

object StaticConfigAgentImpl {
  def loadSnapshot(
    bytes: Array[Byte],
    context: golem.runtime.SnapshotRestoreContext
  ): Future[StaticConfigAgentImpl] = Future.successful {
    val instance = new StaticConfigAgentImpl(context.identity[String](0), context.config[WrappedValues])
    instance.captured = new String(bytes, "UTF-8")
    instance
  }
}

@agentDefinition()
trait DirectConfigAgent extends BaseAgent with AgentConfig[Values] {
  class Id(val name: String)
  def read(): Future[String]
}

@agentImplementation()
final class DirectConfigAgentImpl(name: String, config: Config[Values]) extends DirectConfigAgent {
  def read(): Future[String] = Future.successful(
    s"$name|${config.settings.label}|${config.settings.count}|${config.slots}|${config.max_chars.value}|${config.recursive}|${config.enabled}"
  )
}
