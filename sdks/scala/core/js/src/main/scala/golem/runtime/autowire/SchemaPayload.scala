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

package golem.runtime.autowire

import golem.host.SchemaWireInterop
import golem.host.js.schema.{JsSchemaGraph, JsSchemaValueTree}
import golem.schema.{
  AgentStreamOutputTransaction,
  AgentStreamOwnership,
  FromSchema,
  FromSchemaError,
  IntoSchema,
  SchemaGraph,
  SchemaValue
}
import golem.schema.wire.{SchemaWire, WitSchemaValueTree}
import golem.runtime.WireAgentInputError
import scala.concurrent.Future
import golem.concurrent.Implicits.global
import scala.util.{Failure, Success}
import scala.util.control.NonFatal

/**
 * The `golem:core/types@2.0.0` host-payload bridge: the single hub that turns
 * the schema-native typeclasses ([[IntoSchema]] / [[FromSchema]], Slice 2) into
 * the JS facades the host boundary speaks ([[JsSchemaGraph]] /
 * [[JsSchemaValueTree]], Slice 3).
 *
 * The pipeline reuses the already-tested layers end to end:
 * `IntoSchema/FromSchema` (recursive model) <-> `SchemaWire` (Slice 1 recursive
 * <-> flat `Wit*`) <-> `SchemaWireInterop` (Slice 3 flat `Wit*` <-> JS `Js*`).
 *
 * This is the host payload encoder for the `golem:core/types@2.0.0` schema
 * model.
 */
object SchemaPayload {

  private[autowire] def withWireInput[A](input: JsSchemaValueTree)(use: WitSchemaValueTree => Future[A]): Future[A] = {
    val ownership = new AgentStreamOwnership
    val result    = try {
      val value =
        try AgentStreamOwnership.capture(ownership)(SchemaWireInterop.valueTreeFromJs(input))
        catch { case NonFatal(error) => throw WireAgentInputError(String.valueOf(error.getMessage)) }
      use(value)
    } catch {
      case error: WireAgentInputError =>
        Future.failed(
          scala.scalajs.js.JavaScriptException(golem.host.js.schema.JsAgentError.invalidInput(error.message))
        )
      case NonFatal(error) => Future.failed(error)
    }
    result.transformWith(completed => ownership.close().flatMap(_ => Future.fromTry(completed)))
  }

  /** The self-contained JS schema graph for `A`. */
  def graph[A](implicit ev: IntoSchema[A]): JsSchemaGraph =
    graphFromModel(ev.graph)

  /** Convert an already-built recursive [[SchemaGraph]] to its JS facade. */
  def graphFromModel(g: SchemaGraph): JsSchemaGraph =
    SchemaWireInterop.graphToJs(SchemaWire.schemaGraphToWit(g))

  /** Encode a value of `A` into a JS schema value tree. */
  def encode[A](value: A)(implicit ev: IntoSchema[A]): JsSchemaValueTree =
    SchemaWireInterop.valueTreeToJs(SchemaWire.schemaValueToWit(ev.toValue(value)))

  /** Decode a JS schema value tree into a value of `A`. */
  def decode[A](tree: JsSchemaValueTree)(implicit ev: FromSchema[A]): Either[FromSchemaError, A] =
    ev.fromValue(SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(tree)))

  /** Stream-aware encoding used by invocation boundaries. */
  def encodeAsync[A](value: A)(implicit ev: IntoSchema[A]): Future[JsSchemaValueTree] =
    encodeValueAsync(ev.toValue(value))

  /** Includes typed conversion in the stream-transfer transaction. */
  def encodeValueAsync(value: => SchemaValue): Future[JsSchemaValueTree] =
    encodePreparedValueAsync(value)(Future.successful)

  private[autowire] def encodePreparedValueAsync(value: => SchemaValue)(
    prepare: SchemaValue => Future[SchemaValue]
  ): Future[JsSchemaValueTree] =
    encodePreparedValueWithWireAsync(value)(prepare).map(_._2)

  /** Like [[encodeValueAsync]], and also returns the wire tree. */
  private[golem] def encodeValueWithWireAsync(value: => SchemaValue): Future[(WitSchemaValueTree, JsSchemaValueTree)] =
    encodePreparedValueWithWireAsync(value)(Future.successful)

  private def encodePreparedValueWithWireAsync(value: => SchemaValue)(
    prepare: SchemaValue => Future[SchemaValue]
  ): Future[(WitSchemaValueTree, JsSchemaValueTree)] = {
    val transaction = new AgentStreamOutputTransaction
    val result      =
      try {
        val prepared = AgentStreamOutputTransaction.capture(transaction) {
          prepare(value)
        }
        prepared.flatMap { value =>
          val wire = AgentStreamOutputTransaction.capture(transaction) {
            SchemaWire.schemaValueToWit(value)
          }
          SchemaWireInterop.valueTreeToJsAsync(wire).map(lowered => (wire, lowered))
        }
      } catch {
        case NonFatal(error) => Future.failed(error)
      }

    result.transformWith {
      case Success(tree)  => transaction.closeUncommitted().map(_ => tree)
      case Failure(error) => transaction.rollback().flatMap(_ => Future.failed(error))
    }
  }

  /**
   * Releases partial result acquisitions on failure, but hands successful
   * streams to the caller.
   */
  def decodeResultAsync[A](decode: => A): Future[A] = {
    val ownership = new AgentStreamOwnership
    try {
      val result = AgentStreamOwnership.capture(ownership)(decode)
      ownership.handoff()
      Future.successful(result)
    } catch {
      case NonFatal(error) => ownership.close().flatMap(_ => Future.failed(error))
    }
  }

  /**
   * Like [[decodeResultAsync]] for a synchronous decoder. A failure closes the
   * streams in the background.
   */
  private[golem] def decodeResult[A](decode: => A): A = {
    val ownership = new AgentStreamOwnership
    try {
      val result = AgentStreamOwnership.capture(ownership)(decode)
      ownership.handoff()
      result
    } catch {
      case NonFatal(error) => ownership.close(); throw error
    }
  }

  /** Releases the resources of a result that no caller receives. */
  private[golem] def discardResult(result: Option[JsSchemaValueTree]): Unit =
    result.foreach { tree =>
      AgentStreamOwnership.cleanup {
        SchemaWire.releaseOwned(SchemaWire.schemaValueFromWit(SchemaWireInterop.valueTreeFromJs(tree)))
        Future.successful(())
      }
    }

  private[autowire] def withDecodedInput[A, B](tree: JsSchemaValueTree)(
    use: Either[FromSchemaError, A] => Future[B]
  )(implicit ev: FromSchema[A]): Future[B] = {
    val ownership = new AgentStreamOwnership
    val result    =
      try {
        val decoded = AgentStreamOwnership.capture(ownership)(decode[A](tree))
        try use(decoded)
        catch {
          case NonFatal(error) => Future.failed(error)
        }
      } catch {
        case NonFatal(error) => Future.failed(error)
      }

    result.transformWith(completed => ownership.close().flatMap(_ => Future.fromTry(completed)))
  }

}
