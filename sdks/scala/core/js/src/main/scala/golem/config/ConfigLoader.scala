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

package golem.config

import golem.host.SecretApi
import golem.runtime.autowire.SchemaPayload
import golem.runtime.rpc.host.AgentHostApi
import golem.schema.{FromSchema, IntoSchema, SchemaGraph, SchemaType, SchemaTypeBody, SchemaValue, SecretSpec}
import golem.schema.wire.{ConcreteCodec, SchemaWire, WitSchemaGraph, WitSchemaValueNode, WireValuesReader}
import golem.host.SchemaWireInterop
import golem.concurrent.Implicits.global
import scala.concurrent.Future
import scala.util.control.NonFatal

private[golem] object ConfigLoader extends ConfigFieldLoader {

  def loadLocalWire[A](path: List[String], graph: WitSchemaGraph, codec: ConcreteCodec[A]): A =
    codec.decode(
      SchemaWireInterop.valueTreeFromJs(AgentHostApi.getConfigValue(path, SchemaWireInterop.graphToJs(graph)))
    )

  def loadSecretWire[A](
    path: List[String],
    graph: WitSchemaGraph,
    handleGraph: WitSchemaGraph,
    codec: ConcreteCodec[A]
  ): Secret[A] =
    new Secret[A](
      path,
      () => {
        val tree =
          SchemaWireInterop.valueTreeFromJs(AgentHostApi.getConfigValue(path, SchemaWireInterop.graphToJs(handleGraph)))
        val reader = new WireValuesReader(tree)
        val handle = try {
          val handle = reader.at(tree.root) { case WitSchemaValueNode.SecretValue(handle) => handle }
          reader.finish()
          handle
        } catch {
          case error: Throwable => reader.abort(); throw error
        }
        borrowAndDrop(handle)(SecretApi.reveal(_, SchemaWireInterop.graphToJs(graph)))
          .map(revealed => codec.decode(SchemaWireInterop.valueTreeFromJs(revealed)))
      },
      () => loadSecretHandleWire(path, handleGraph),
      macVerifier(() => loadSecretHandleWire(path, handleGraph))
    )

  override def loadLocal[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): A =
    loadValue[A](path)

  override def loadSecret[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): Secret[A] =
    new Secret[A](
      path,
      () => loadSecretValue[A](path),
      () => loadSecretHandle[A](path),
      macVerifier(() => loadSecretHandle[A](path))
    )

  def loadConfig[T](builder: ConfigBuilder[T]): Config[T] =
    Config.eager(builder.build(Nil, this))

  def createLazyConfig[T](builder: ConfigBuilder[T]): Config[T] =
    Config(() => builder.build(Nil, ConfigLoader))

  /**
   * Fetches the host config value at `path` as a `schema-value-tree`, passing
   * the expected schema graph (derived from `IntoSchema[A]`) as a migration
   * hint, then decodes it via `FromSchema[A]`.
   */
  def loadValue[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): A = {
    val expectedGraph = SchemaPayload.graphFromModel(ConfigSchema.canonicalGraph(into.graph))
    val tree          = AgentHostApi.getConfigValue(path, expectedGraph)
    SchemaPayload.decode[A](tree) match {
      case Right(a)  => a
      case Left(err) =>
        throw new RuntimeException(s"Failed to decode config value at path ${path.mkString(".")}: $err")
    }
  }

  private[golem] def loadSecretHandle[A](
    path: List[String]
  )(implicit into: IntoSchema[A]): golem.schema.GuestSecretHandle = {
    val expectedHandleGraph = SchemaPayload.graphFromModel(secretGraph(ConfigSchema.canonicalGraph(into.graph)))
    val handleTree          = AgentHostApi.getConfigValue(path, expectedHandleGraph)
    val handleValue         = SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(handleTree))
    handleValue match {
      case SchemaValue.SecretValue(h) => h
      case other                      =>
        throw new RuntimeException(s"Expected secret handle at path ${path.mkString(".")}, got $other")
    }
  }

  private def loadSecretHandleWire(path: List[String], handleGraph: WitSchemaGraph): golem.schema.GuestSecretHandle = {
    val tree = SchemaWireInterop.valueTreeFromJs(
      AgentHostApi.getConfigValue(path, SchemaWireInterop.graphToJs(handleGraph))
    )
    val reader = new WireValuesReader(tree)
    try {
      val handle = reader.at(tree.root) { case WitSchemaValueNode.SecretValue(handle) => handle }
      reader.finish()
      handle
    } catch {
      case error: Throwable => reader.abort(); throw error
    }
  }

  private def loadSecretValue[A](path: List[String])(implicit into: IntoSchema[A], from: FromSchema[A]): Future[A] = {
    val handle     = loadSecretHandle[A](path)
    val innerGraph = SchemaPayload.graphFromModel(ConfigSchema.canonicalGraph(into.graph))
    borrowAndDrop(handle)(SecretApi.reveal(_, innerGraph)).map { revealed =>
      SchemaPayload.decode[A](revealed) match {
        case Right(a)  => a
        case Left(err) =>
          throw new RuntimeException(s"Failed to decode revealed secret at path ${path.mkString(".")}: $err")
      }
    }
  }

  private def macVerifier(
    loadHandle: () => golem.schema.GuestSecretHandle
  ): (MacAlgorithm, Array[Byte], MacSignature) => Future[Boolean] =
    (algorithm, message, signature) =>
      borrowAndDrop(loadHandle())(SecretApi.verifyMac(_, algorithm, message, signature))

  private def borrowAndDrop[A](
    handle: golem.schema.GuestSecretHandle
  )(call: golem.schema.GuestSecretHandle => Future[A]): Future[A] = {
    val result =
      try call(handle)
      catch {
        case NonFatal(error) => dropSecretHandle(handle); throw error
      }
    result.andThen { case _ => dropSecretHandle(handle) }
  }

  private def dropSecretHandle(handle: golem.schema.GuestSecretHandle): Unit =
    handle.take().foreach { raw =>
      val resource = raw.asInstanceOf[scala.scalajs.js.Dynamic]
      val symbol   = scala.scalajs.js.Dynamic.global.Symbol.selectDynamic("dispose")
      scala.scalajs.js.Dynamic.global.Reflect.get(resource, symbol).applyDynamic("call")(resource)
    }

  private def secretGraph(inner: SchemaGraph): SchemaGraph =
    SchemaGraph(inner.defs, SchemaType(SchemaTypeBody.SecretType(SecretSpec(inner.root))))
}
